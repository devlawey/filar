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

/// What a command does when run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashAction {
    /// The key help overlay (F1).
    Help,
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
}

/// The built-in commands, in palette order.
pub const COMMANDS: &[SlashCommand] = &[SlashCommand {
    name: "help",
    usage: "",
    description: "keys and commands (F1)",
    action: SlashAction::Help,
}];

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

/// The command named exactly `name` (either layout).
pub fn find(name: &str) -> Option<&'static SlashCommand> {
    let folded = fold_name(name);
    COMMANDS.iter().find(|c| c.name == folded)
}

/// Commands for the palette, given the input line: those whose name starts
/// with the typed name, then those that contain it; everything for `/`
/// alone. Once arguments are typed only the exact command stays.
pub fn filter(input: &str) -> Vec<&'static SlashCommand> {
    let Some((name, _)) = parse(input) else {
        return COMMANDS.iter().collect();
    };
    let typed_args = input
        .trim_start()
        .strip_prefix('/')
        .is_some_and(|rest| rest.contains(char::is_whitespace));
    if typed_args {
        return find(name).into_iter().collect();
    }
    let folded = fold_name(name);
    let mut out: Vec<&'static SlashCommand> =
        COMMANDS.iter().filter(|c| c.name.starts_with(&folded)).collect();
    out.extend(
        COMMANDS
            .iter()
            .filter(|c| !c.name.starts_with(&folded) && c.name.contains(&folded)),
    );
    out
}

/// The hint for a name that is no command: what is there instead.
pub fn unknown_hint(name: &str) -> String {
    let list: Vec<String> = COMMANDS.iter().map(|c| format!("/{}", c.name)).collect();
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
        assert_eq!(find("рудз").map(|c| c.action), Some(SlashAction::Help));
        assert!(find("nope").is_none());
    }

    #[test]
    fn the_palette_filters_as_the_name_is_typed() {
        assert_eq!(filter("/").len(), COMMANDS.len());
        assert_eq!(filter("/he").first().map(|c| c.name), Some("help"));
        assert_eq!(filter("/el").first().map(|c| c.name), Some("help"), "contains");
        assert_eq!(filter("/ру").first().map(|c| c.name), Some("help"), "ЙЦУКЕН");
        assert!(filter("/zzz").is_empty());
        assert_eq!(filter("/help x").len(), 1, "args: the exact command only");
        assert!(filter("/he x").is_empty(), "args after a partial name: nothing");
    }

    #[test]
    fn the_unknown_hint_lists_the_commands() {
        let hint = unknown_hint("foo");
        assert!(hint.contains("/foo") && hint.contains("/help"), "{hint}");
    }
}
