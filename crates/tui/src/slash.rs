//! Slash commands (#725): a registry of built-in commands typed as
//! `/name args` in an empty input line, and the pure parts of the palette —
//! parsing, name matching on either keyboard layout, filtering.
//!
//! A slash command only drives the existing UI paths (an overlay, a
//! setting): it is never sent to the agent and never runs anything on the
//! target by itself, so it adds no way around the confirmation gate.
//!
//! Where `/` starts the palette: at the start of an **empty** input line. In
//! the middle of text `/` at the start of a path token still opens the path
//! picker (#351), a second `/` types a literal slash (#670) — also in the
//! palette, so `//etc/hosts` stays a path for the agent — and
//! Ctrl+Shift+F/D stay the picker.

/// What a command does when run: each one is a path the keys already take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashAction {
    /// The runbook list of the export folder → plan → preview (#668).
    Runbook,
    /// The plan preview of the newest runbook (latest modification time).
    Replay,
    /// The host overlay (Ctrl+O); with a name, that host at once.
    Host,
    /// A new local tab (Ctrl+N).
    New,
    /// Close the tab (Ctrl+W).
    Close,
    /// Two panes in the tab (Ctrl+arrows).
    Split,
    /// The tab's confirmation mode (F2 for `explain`).
    Mode,
    /// The tab's LLM profile (Ctrl+L).
    Profile,
    /// Save the session (Ctrl+S).
    Save,
    /// The key help overlay (F1).
    Help,
}

/// Whether a command takes arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashArgs {
    /// None: arguments are an error.
    None,
    /// One, optional.
    Optional,
    /// One, required.
    Required,
}

/// A built-in slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    /// Name typed after `/`, lowercase Latin.
    pub name: &'static str,
    /// Arguments as shown in the palette (`<имя>`), empty if none.
    pub usage: &'static str,
    /// One line for the palette.
    pub description: &'static str,
    /// What it does.
    pub action: SlashAction,
    /// Whether it takes an argument.
    pub args: SlashArgs,
}

/// Confirmation modes `/mode` accepts, as typed.
pub const MODE_NAMES: [&str; 4] = ["always", "allowlist", "explain", "never"];

/// The built-in commands, in palette order.
pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "runbook",
        usage: "",
        description: "runbooks of the export folder → plan → preview",
        action: SlashAction::Runbook,
        args: SlashArgs::None,
    },
    SlashCommand {
        name: "replay",
        usage: "",
        description: "plan of the newest runbook (by file time)",
        action: SlashAction::Replay,
        args: SlashArgs::None,
    },
    SlashCommand {
        name: "host",
        usage: "[name]",
        description: "pick a target (Ctrl+O); with a name — connect to it",
        action: SlashAction::Host,
        args: SlashArgs::Optional,
    },
    SlashCommand {
        name: "new",
        usage: "",
        description: "new local tab (Ctrl+N)",
        action: SlashAction::New,
        args: SlashArgs::None,
    },
    SlashCommand {
        name: "close",
        usage: "",
        description: "close the tab (Ctrl+W)",
        action: SlashAction::Close,
        args: SlashArgs::None,
    },
    SlashCommand {
        name: "split",
        usage: "[v|h]",
        description: "split the tab: v side by side, h stacked; again — close",
        action: SlashAction::Split,
        args: SlashArgs::Optional,
    },
    SlashCommand {
        name: "mode",
        usage: "<always|allowlist|explain|never>",
        description: "confirmation mode of the tab (never looser than config)",
        action: SlashAction::Mode,
        args: SlashArgs::Required,
    },
    SlashCommand {
        name: "profile",
        usage: "<name>",
        description: "LLM profile of the tab (Ctrl+L)",
        action: SlashAction::Profile,
        args: SlashArgs::Required,
    },
    SlashCommand {
        name: "save",
        usage: "",
        description: "save the session to .md (Ctrl+S)",
        action: SlashAction::Save,
        args: SlashArgs::None,
    },
    SlashCommand {
        name: "help",
        usage: "",
        description: "keys and commands (F1)",
        action: SlashAction::Help,
        args: SlashArgs::None,
    },
];

/// Split `/name args` into the name as typed and the trimmed arguments.
///
/// `None` when the line does not start with a single `/` followed by a name
/// character: `//…` is a literal slash (#670), `/` alone has no name yet.
pub fn parse(input: &str) -> Option<(&str, &str)> {
    let rest = input.trim_start().strip_prefix('/')?;
    if rest.starts_with('/') {
        return None;
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, args) = rest.split_at(end);
    if name.is_empty() {
        return None;
    }
    Some((name, args.trim()))
}

/// A command name as typed, folded for matching: lowercase, and Cyrillic
/// letters read as the Latin key at the same place (ЙЦУКЕН), so `/кгтищщл`
/// typed on the Russian layout is `/runbook` — as other overlays take `ф`
/// for `a`.
pub fn fold_name(name: &str) -> String {
    name.chars()
        .flat_map(char::to_lowercase)
        .map(|c| crate::terminal::latin_key_for(c).unwrap_or(c))
        .collect()
}

/// The built-in command named exactly `name` (either layout).
pub fn find_builtin(name: &str) -> Option<&'static SlashCommand> {
    let folded = fold_name(name);
    COMMANDS.iter().find(|c| c.name == folded)
}

/// What a palette row runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashTarget {
    /// A built-in command.
    Builtin(&'static SlashCommand),
    /// An alias from `[[slash_aliases]]` (#727): the built-in command it
    /// names and that command's arguments.
    Alias {
        /// The built-in command.
        command: &'static SlashCommand,
        /// Its arguments as written in the config.
        args: String,
    },
}

/// One row of the palette: a built-in command or an alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashItem {
    /// Name typed after `/`.
    pub name: String,
    /// Arguments as shown (`<имя>`), empty if none.
    pub usage: String,
    /// One line: the command's description, or what an alias expands to.
    pub description: String,
    /// What it runs.
    pub target: SlashTarget,
}

impl SlashItem {
    fn builtin(cmd: &'static SlashCommand) -> Self {
        Self {
            name: cmd.name.to_string(),
            usage: cmd.usage.to_string(),
            description: cmd.description.to_string(),
            target: SlashTarget::Builtin(cmd),
        }
    }

    /// The built-in command to run and its arguments: an alias's own
    /// arguments first, then those typed after the alias.
    pub fn resolve(&self, typed_args: &str) -> (&'static SlashCommand, String) {
        match &self.target {
            SlashTarget::Builtin(cmd) => (cmd, typed_args.to_string()),
            SlashTarget::Alias { command, args } => {
                let joined = [args.as_str(), typed_args]
                    .iter()
                    .filter(|a| !a.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ");
                (command, joined)
            }
        }
    }
}

/// An alias from the config as a palette row, or why it cannot be one: its
/// name is a built-in command's, or its command is no built-in command (an
/// alias of an alias included), or the arguments do not fit that command.
/// The config already checked the shape (`SlashAlias::validate`).
pub fn alias_item(alias: &filar_core::SlashAlias) -> Result<SlashItem, String> {
    if find_builtin(&alias.name).is_some() {
        return Err(format!(
            "алиас /{} совпадает со встроенной командой и не загружен",
            alias.name
        ));
    }
    let Some((name, args)) = parse(alias.command.trim()) else {
        return Err(format!("алиас /{}: «{}» — не slash-команда", alias.name, alias.command));
    };
    let Some(command) = find_builtin(name) else {
        return Err(format!(
            "алиас /{}: «/{name}» — не встроенная команда (алиас может вызывать только \
             встроенную команду)",
            alias.name
        ));
    };
    if command.args == SlashArgs::None && !args.is_empty() {
        return Err(format!(
            "алиас /{}: /{} не принимает аргументов",
            alias.name, command.name
        ));
    }
    let shown = if args.is_empty() {
        format!("/{}", command.name)
    } else {
        format!("/{} {args}", command.name)
    };
    Ok(SlashItem {
        name: alias.name.clone(),
        usage: String::new(),
        description: format!("→ {shown}"),
        target: SlashTarget::Alias {
            command,
            args: args.to_string(),
        },
    })
}

/// Every palette row: the built-in commands, then the aliases.
pub fn all_items(aliases: &[SlashItem]) -> Vec<SlashItem> {
    COMMANDS
        .iter()
        .map(SlashItem::builtin)
        .chain(aliases.iter().cloned())
        .collect()
}

/// The row named exactly `name` (either layout): a built-in command or an
/// alias.
pub fn find(name: &str, aliases: &[SlashItem]) -> Option<SlashItem> {
    let folded = fold_name(name);
    all_items(aliases).into_iter().find(|i| i.name == folded)
}

/// Rows for the palette, given the input line: those whose name starts
/// with the typed name, then those that contain it; everything for `/`
/// alone. Once arguments are typed only the exact row stays.
pub fn filter(input: &str, aliases: &[SlashItem]) -> Vec<SlashItem> {
    let Some((name, _)) = parse(input) else {
        return all_items(aliases);
    };
    let typed_args = input
        .trim_start()
        .strip_prefix('/')
        .is_some_and(|rest| rest.contains(char::is_whitespace));
    if typed_args {
        return find(name, aliases).into_iter().collect();
    }
    let folded = fold_name(name);
    let items = all_items(aliases);
    let (mut out, rest): (Vec<SlashItem>, Vec<SlashItem>) =
        items.into_iter().partition(|i| i.name.starts_with(&folded));
    out.extend(rest.into_iter().filter(|i| i.name.contains(&folded)));
    out
}

/// The hint for a name that is no command: what is there instead.
pub fn unknown_hint(name: &str, aliases: &[SlashItem]) -> String {
    let list: Vec<String> = all_items(aliases).iter().map(|c| format!("/{}", c.name)).collect();
    format!(
        "Нет команды /{name}. Доступны: {}. Текст агенту не отправлен; \
         путь, начинающийся со слэша, вводится как //путь.",
        list.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_splits_name_and_args() {
        assert_eq!(parse("/help"), Some(("help", "")));
        assert_eq!(parse("/host  web1 "), Some(("host", "web1")));
        assert_eq!(parse("  /mode never"), Some(("mode", "never")));
        assert_eq!(parse("/"), None, "no name yet");
        assert_eq!(parse("//etc/hosts"), None, "a literal slash (#670)");
        assert_eq!(parse("/ help"), None);
        assert_eq!(parse("help"), None);
    }

    #[test]
    fn names_match_on_the_russian_layout() {
        assert_eq!(fold_name("HELP"), "help");
        assert_eq!(fold_name("рудз"), "help");
        assert_eq!(find_builtin("рудз").map(|c| c.action), Some(SlashAction::Help));
        assert!(find_builtin("nope").is_none());
    }

    fn names(items: &[SlashItem]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn the_palette_filters_as_the_name_is_typed() {
        let f = |q: &str| filter(q, &[]);
        assert_eq!(f("/").len(), COMMANDS.len());
        assert_eq!(names(&f("/he")).first(), Some(&"help"));
        assert_eq!(names(&f("/elp")).first(), Some(&"help"), "contains");
        // Prefix matches come before those that only contain the name.
        let r = f("/r");
        assert_eq!(&names(&r)[..2], ["runbook", "replay"]);
        assert!(names(&r).contains(&"profile"));
        assert_eq!(names(&f("/ру")).first(), Some(&"help"), "ЙЦУКЕН");
        assert!(f("/zzz").is_empty());
        assert_eq!(f("/help x").len(), 1, "args: the exact command only");
        assert!(f("/he x").is_empty(), "args after a partial name: nothing");
    }

    fn alias(name: &str, command: &str) -> filar_core::SlashAlias {
        filar_core::SlashAlias {
            name: name.into(),
            command: command.into(),
        }
    }

    #[test]
    fn aliases_name_one_builtin_command() {
        // #727
        let web = alias_item(&alias("web", "/host web1")).unwrap();
        assert_eq!(web.description, "→ /host web1");
        let (cmd, args) = web.resolve("");
        assert_eq!((cmd.action, args.as_str()), (SlashAction::Host, "web1"));
        let rb = alias_item(&alias("rb", " /RUNBOOK ")).unwrap();
        assert_eq!(rb.resolve("").0.action, SlashAction::Runbook);
        // Typed arguments follow the alias's own.
        let h = alias_item(&alias("h", "/host")).unwrap();
        assert_eq!(h.resolve("db1").1, "db1");
        // Refused: a built-in's name, no built-in, an alias of an alias,
        // arguments a command does not take.
        assert!(alias_item(&alias("host", "/help")).is_err());
        assert!(alias_item(&alias("x", "/nope")).is_err());
        assert!(alias_item(&alias("y", "/web")).is_err(), "alias of an alias");
        assert!(alias_item(&alias("z", "/new now")).is_err());
    }

    #[test]
    fn the_palette_lists_aliases_after_the_builtins() {
        let aliases = vec![alias_item(&alias("web", "/host web1")).unwrap()];
        let all = filter("/", &aliases);
        assert_eq!(all.len(), COMMANDS.len() + 1);
        assert_eq!(all.last().map(|i| i.name.as_str()), Some("web"));
        assert_eq!(names(&filter("/we", &aliases)), ["web"]);
        assert_eq!(find("цуи", &aliases).map(|i| i.name), Some("web".into()), "ЙЦУКЕН");
        assert!(unknown_hint("x", &aliases).contains("/web"));
    }

    #[test]
    fn the_unknown_hint_lists_the_commands() {
        let hint = unknown_hint("foo", &[]);
        assert!(hint.contains("/foo") && hint.contains("/help"), "{hint}");
    }
}
