//! The slash-command palette in the input line (#725): `/` at the start of
//! an empty line opens it, the line itself is the query, Enter runs the
//! command. Pure parsing and the registry live in [`crate::slash`].

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use filar_core::ChatBlock;

use filar_core::CommandConfirmMode;

use super::{App, AppMode, HostSelectRow};
use crate::slash::{self, SlashAction, SlashArgs, SlashCommand, SlashItem};

/// What `/runbook` or `/replay` asked the picker for once it opens (#726).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunbookOpen {
    /// The runbook list (Tab in the picker).
    List,
    /// The newest runbook's plan (Tab, then Enter on the first row).
    Newest,
}

/// The key event a hotkey path is reached by: the command runs that path
/// itself, refusals and all, instead of a copy of it.
fn hotkey(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

/// State of the open palette; the query is `App::input`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlashPalette {
    /// Highlighted row among the filtered commands.
    pub selected: usize,
}

impl App {
    /// Open the palette with `/` in the empty input line.
    pub(super) fn open_slash_palette(&mut self) {
        self.input = "/".into();
        self.cursor_pos = 1;
        self.slash_palette = Some(SlashPalette::default());
    }

    /// Close the palette; `clear` also empties the input line.
    pub(crate) fn close_slash_palette(&mut self, clear: bool) {
        self.slash_palette = None;
        if clear {
            self.input.clear();
            self.cursor_pos = 0;
        }
    }

    /// The palette is open and its line is still a command: what the
    /// renderer and the keys go by, so an edit that took the `/` away (a
    /// cursor move, Delete) never leaves it drawn over plain text (#803
    /// review).
    pub(crate) fn slash_palette_open(&self) -> bool {
        self.slash_palette.is_some() && self.input.trim_start().starts_with('/')
    }

    /// The rows the palette lists for the current input: built-in
    /// commands and aliases.
    pub(crate) fn slash_matches(&self) -> Vec<SlashItem> {
        slash::filter(&self.input, &self.slash_aliases)
    }

    /// Load `[[slash_aliases]]` (#727): each alias must name one built-in
    /// command; the others are left out, and the reasons are returned for
    /// the feed. Replaces any aliases loaded before.
    pub fn set_slash_aliases(&mut self, aliases: &[filar_core::SlashAlias]) -> Vec<String> {
        let mut problems = Vec::new();
        self.slash_aliases = aliases
            .iter()
            .filter_map(|a| slash::alias_item(a).map_err(|e| problems.push(e)).ok())
            .collect();
        problems
    }

    /// Keys while the palette is open. `true` when the key was taken; keys
    /// it leaves (cursor moves, Ctrl combinations) go on as usual.
    pub(super) fn handle_slash_palette_key(&mut self, key: &KeyEvent) -> bool {
        if self.slash_palette.is_none() {
            return false;
        }
        // The line stopped being a command (a tab switch, a recalled line):
        // the palette has nothing to show.
        if !self.input.trim_start().starts_with('/') {
            self.slash_palette = None;
            return false;
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        // A Ctrl/Alt key (another overlay, a tab switch, quit) ends the
        // palette and its `/…` line before it goes on, so two input states
        // never coexist and the line is not sent as text later (#803
        // review). Ctrl+V pastes into the query.
        let paste = matches!(key.code, KeyCode::Char('v' | 'V' | 'м' | 'М'))
            && key.modifiers.contains(KeyModifiers::CONTROL);
        if !plain && !paste {
            self.close_slash_palette(true);
            return false;
        }
        match key.code {
            KeyCode::Esc => {
                self.close_slash_palette(true);
                true
            }
            KeyCode::Up => {
                if let Some(p) = self.slash_palette.as_mut() {
                    p.selected = p.selected.saturating_sub(1);
                }
                true
            }
            KeyCode::Down => {
                let n = self.slash_matches().len();
                if let Some(p) = self.slash_palette.as_mut() {
                    if p.selected + 1 < n {
                        p.selected += 1;
                    }
                }
                true
            }
            // Completes the name only: arguments typed after it stay (#803
            // review).
            KeyCode::Tab => {
                if let Some(cmd) = self.selected_slash_command() {
                    // Leading spaces stay as typed (#803 review).
                    let lead_len = self.input.len() - self.input.trim_start().len();
                    let (lead, line) = self.input.split_at(lead_len);
                    let lead = lead.to_string();
                    let after_slash = line.strip_prefix('/').unwrap_or(line);
                    let name_end = after_slash
                        .find(char::is_whitespace)
                        .unwrap_or(after_slash.len());
                    let rest = &after_slash[name_end..];
                    let rest = if rest.is_empty() { " " } else { rest }.to_string();
                    let name_part = format!("{lead}/{}", cmd.name);
                    let cursor = name_part.chars().count() + 1;
                    self.input = format!("{name_part}{rest}");
                    self.cursor_pos = cursor.min(self.input.chars().count());
                    self.reset_slash_selection();
                }
                true
            }
            KeyCode::Enter => {
                if self.input.trim_start().starts_with("//") {
                    // A literal-slash line that got here by editing: plain
                    // text for the usual Enter, never the highlighted command.
                    self.close_slash_palette(false);
                    return false;
                }
                self.submit_slash_line();
                true
            }
            // A second `/` at the opening slash (right before or after it,
            // also with text after it) is a literal slash, as in the path
            // picker (#670): the keystroke is the escape, the palette closes
            // and the line stays as typed — `//etc/hosts` goes to the agent
            // as `/etc/hosts` (#803 review).
            KeyCode::Char('/') if plain && self.at_opening_slash() => {
                self.close_slash_palette(false);
                self.history_pos = None;
                true
            }
            KeyCode::Char(c) if plain => {
                self.history_pos = None;
                self.insert_char(c);
                if !self.input.trim_start().starts_with('/') {
                    // Typed in front of the `/` (after Left/Home): plain
                    // text now (#803 review).
                    self.slash_palette = None;
                } else {
                    self.reset_slash_selection();
                }
                true
            }
            KeyCode::Delete => {
                self.delete_at_cursor();
                if !self.input.trim_start().starts_with('/') {
                    self.close_slash_palette(false);
                } else {
                    self.reset_slash_selection();
                }
                true
            }
            KeyCode::Backspace => {
                self.history_pos = None;
                self.backspace_at_cursor();
                if !self.input.trim_start().starts_with('/') {
                    // The slash itself is gone: plain input again.
                    self.close_slash_palette(false);
                } else {
                    self.reset_slash_selection();
                }
                true
            }
            _ => false,
        }
    }

    /// The cursor is right before or after the line's opening `/`.
    fn at_opening_slash(&self) -> bool {
        let lead = self.input.chars().take_while(|c| c.is_whitespace()).count();
        self.cursor_pos == lead || self.cursor_pos == lead + 1
    }

    /// The highlighted row, if the filter left any.
    fn selected_slash_command(&self) -> Option<SlashItem> {
        let mut matches = self.slash_matches();
        let selected = self.slash_palette.as_ref().map_or(0, |p| p.selected);
        if matches.is_empty() {
            return None;
        }
        Some(matches.swap_remove(selected.min(matches.len() - 1)))
    }

    fn reset_slash_selection(&mut self) {
        if let Some(p) = self.slash_palette.as_mut() {
            p.selected = 0;
        }
    }

    /// Enter in the palette: run the command typed exactly, else the
    /// highlighted one; a name that is no command gets a hint. Never sent
    /// to the agent.
    fn submit_slash_line(&mut self) {
        let line = self.input.clone();
        let (typed, args) = match slash::parse(&line) {
            Some((name, args)) => (Some(name.to_string()), args.to_string()),
            None => (None, String::new()),
        };
        let item = typed
            .as_deref()
            .and_then(|name| slash::find(name, &self.slash_aliases))
            .or_else(|| self.selected_slash_command());
        self.close_slash_palette(true);
        match item {
            // An alias runs the built-in command it names, through the same
            // checks (#727): it adds no path of its own.
            Some(item) => {
                let (cmd, args) = item.resolve(&args);
                self.run_slash_command(cmd, &args);
            }
            None => {
                let name = typed.unwrap_or_default();
                let hint = slash::unknown_hint(&name, &self.slash_aliases);
                self.push_message(ChatBlock::System(hint));
                self.scroll = 0;
            }
        }
    }

    /// Say something about a command in the feed.
    fn slash_note(&mut self, text: String) {
        self.push_message(ChatBlock::System(text));
        self.scroll = 0;
    }

    /// Run a command: it calls the UI path the keys already take (#726).
    /// Arguments are checked first; nothing reaches the agent or the target.
    pub(crate) fn run_slash_command(&mut self, cmd: &SlashCommand, args: &str) {
        match (cmd.args, args.is_empty()) {
            (SlashArgs::None, false) => {
                self.slash_note(format!("/{} не принимает аргументов.", cmd.name));
                return;
            }
            (SlashArgs::Required, true) => {
                let hint = self.slash_arg_hint(cmd.action);
                self.slash_note(format!("Использование: /{} {}. {hint}", cmd.name, cmd.usage));
                return;
            }
            _ => {}
        }
        if self.mode != AppMode::Normal {
            return;
        }
        let ctrl = KeyModifiers::CONTROL;
        match cmd.action {
            SlashAction::Help => self.handle_key(hotkey(KeyCode::F(1), KeyModifiers::NONE)),
            SlashAction::Save => self.handle_key(hotkey(KeyCode::Char('s'), ctrl)),
            SlashAction::New => self.handle_key(hotkey(KeyCode::Char('n'), ctrl)),
            SlashAction::Close => self.handle_key(hotkey(KeyCode::Char('w'), ctrl)),
            SlashAction::Host => self.slash_host(args),
            SlashAction::Split => self.slash_split(args),
            SlashAction::Profile => self.slash_profile(args),
            SlashAction::Mode => self.slash_mode(args),
            SlashAction::Runbook => self.slash_runbook(RunbookOpen::List),
            SlashAction::Replay => self.slash_runbook(RunbookOpen::Newest),
        }
    }

    /// What a required argument may be, for the usage line.
    fn slash_arg_hint(&self, action: SlashAction) -> String {
        match action {
            SlashAction::Mode => format!("Режимы: {}.", slash::MODE_NAMES.join(", ")),
            SlashAction::Profile if self.profiles.is_empty() => {
                "Профили LLM не настроены ([[llm_profiles]] в config.toml).".into()
            }
            SlashAction::Profile => {
                let names: Vec<&str> = self.profiles.iter().map(|p| p.name.as_str()).collect();
                format!("Профили: {}.", names.join(", "))
            }
            _ => String::new(),
        }
    }

    /// `/host [name]`: the Ctrl+O overlay; with a name, the overlay's search
    /// is the name and a single exact match is chosen as Enter would.
    fn slash_host(&mut self, name: &str) {
        self.handle_key(hotkey(KeyCode::Char('o'), KeyModifiers::CONTROL));
        if name.is_empty() || !self.host_select_visible {
            return;
        }
        self.host_select_query = name.to_string();
        let rows = self.host_select_rows();
        let exact: Vec<usize> = rows
            .iter()
            .filter(|r| {
                self.host_row_name(r)
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .filter_map(HostSelectRow::selection_index)
            .collect();
        if let [idx] = exact[..] {
            self.host_select_index = idx;
            self.handle_key(hotkey(KeyCode::Enter, KeyModifiers::NONE));
            return;
        }
        // No single exact match: the overlay stays open on the search.
        self.host_select_ensure_visible();
        if !rows.iter().any(|r| r.selection_index().is_some()) {
            self.slash_note(format!(
                "Нет цели «{name}»: список Ctrl+O открыт, поиск можно поправить."
            ));
        }
    }

    /// The name a host-overlay row stands for, as typed in `/host`.
    fn host_row_name(&self, row: &HostSelectRow) -> Option<&str> {
        match *row {
            HostSelectRow::Local => Some("local"),
            HostSelectRow::Target(i) => self.ssh_targets.get(i).map(|t| t.name.as_str()),
            HostSelectRow::Kube { cluster, .. } => {
                self.kube_clusters.get(cluster).map(|t| t.name.as_str())
            }
            HostSelectRow::Group { group, .. } => {
                self.host_groups.get(group).map(|g| g.name.as_str())
            }
            HostSelectRow::Winrm { target, .. } => {
                self.winrm_targets.get(target).map(|t| t.name.as_str())
            }
            HostSelectRow::Net { target, .. } => {
                self.net_targets.get(target).map(|t| t.name.as_str())
            }
            HostSelectRow::Db { target, .. } => {
                self.db_targets.get(target).map(|t| t.name.as_str())
            }
            _ => None,
        }
    }

    /// `/profile <name>`: what Ctrl+L does, for the named profile.
    fn slash_profile(&mut self, name: &str) {
        // The exact name first: `ds` and `DS` are different profiles; case
        // is forgiven only when it names one profile (#804 review).
        let exact = self.profiles.iter().position(|p| p.name == name);
        let folded: Vec<usize> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| p.name.eq_ignore_ascii_case(name))
            .map(|(i, _)| i)
            .collect();
        let found = exact.or(match folded[..] {
            [only] => Some(only),
            _ => None,
        });
        match found {
            Some(idx) => self.switch_llm_profile(idx),
            None => {
                let hint = self.slash_arg_hint(SlashAction::Profile);
                self.slash_note(format!("Нет профиля «{name}». {hint}"));
            }
        }
    }

    /// `/mode <name>`: the tab's own confirmation mode. `explain` is F2.
    /// A command may tighten the gate freely but never open it wider than
    /// `confirm_mode` in config.toml (`global_confirm_mode`): with a
    /// stricter global mode, `/mode never` is refused — an alias too. The tag-policy floor
    /// applies on top, as for F2 (#414).
    fn slash_mode(&mut self, name: &str) {
        let wanted = match name.to_ascii_lowercase().as_str() {
            "always" => CommandConfirmMode::Always,
            "allowlist" => CommandConfirmMode::Allowlist,
            "explain" => CommandConfirmMode::Explain,
            "never" => CommandConfirmMode::Never,
            _ => {
                self.slash_note(format!(
                    "Нет режима «{name}». Режимы: {}.",
                    slash::MODE_NAMES.join(", ")
                ));
                return;
            }
        };
        let current = self.sessions[self.active].confirm_mode;
        if wanted == current {
            self.slash_note(format!("Режим подтверждения уже {name}."));
            return;
        }
        // Explain is F2's toggle and always allowed; the ceiling is for the
        // other modes (#804 review).
        let ceiling = self.global_confirm_mode;
        if wanted != CommandConfirmMode::Explain && wanted.strictness() < ceiling.strictness() {
            self.slash_note(format!(
                "Режим {} мягче, чем {} из конфигурации: команда не ослабляет гейт                  сверх запуска. Измените confirm_mode в config.toml.",
                crate::ui::confirm_mode_name(wanted),
                crate::ui::confirm_mode_name(ceiling)
            ));
            return;
        }
        // Leaving or entering Explain is F2's path: transcript, pending
        // confirmation, messages.
        if current == CommandConfirmMode::Explain || wanted == CommandConfirmMode::Explain {
            self.toggle_explain_mode();
        }
        if wanted != CommandConfirmMode::Explain {
            self.sessions[self.active].confirm_mode = wanted;
            self.sync_confirm_mode();
        }
        let effective = self.confirm_mode;
        let mut msg = format!(
            "Режим подтверждения вкладки: {}.",
            crate::ui::confirm_mode_name(wanted)
        );
        if effective != wanted {
            msg.push_str(&format!(
                " Политика тегов цели держит {}.",
                crate::ui::confirm_mode_name(effective)
            ));
        } else if wanted == CommandConfirmMode::Never {
            msg.push_str(" ⚠️ Команды агента выполняются без подтверждения.");
        }
        self.slash_note(msg);
    }

    /// `/runbook` and `/replay`: the path picker (Ctrl+Shift+F), switched to
    /// the runbook list once it opens. Refused where runbooks are not
    /// offered (fleet, cluster and pod tabs, #668).
    fn slash_runbook(&mut self, open: RunbookOpen) {
        if !self.runbooks_available() {
            self.slash_note(
                "Ранбуки доступны в локальной и SSH-вкладке: во флоте и во вкладках                  кластера и пода их нет."
                    .into(),
            );
            return;
        }
        self.handle_key(hotkey(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        // Armed only once the picker is queued (a refusal queues nothing);
        // any other picker request clears it again (#804 review).
        if self.pending_path_picker.is_some() {
            self.pending_runbook_open = Some(open);
        }
    }

    /// The picker has opened for `/runbook` or `/replay`: Tab, then for
    /// `/replay` Enter on the newest runbook.
    pub(super) fn finish_runbook_open(&mut self, open: RunbookOpen) {
        self.toggle_picker_source();
        if open == RunbookOpen::Newest {
            if self.runbook_picker.entries.is_empty() {
                if self.runbook_picker.error.is_none() {
                    self.runbook_picker.error =
                        Some("ранбуков нет: сохраните сессию (Ctrl+S) с save_runbook".into());
                }
                return;
            }
            self.runbook_picker.index = 0;
            self.request_replay_plan();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppMode;
    use filar_core::CommandConfirmMode;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typed(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn app() -> App {
        App::new("test".into(), CommandConfirmMode::Always)
    }

    fn last_system(app: &App) -> String {
        app.messages
            .iter()
            .rev()
            .find_map(|m| match m {
                ChatBlock::System(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn slash_in_an_empty_line_opens_the_palette_not_the_picker() {
        let mut app = app();
        typed(&mut app, "/");
        assert!(app.slash_palette.is_some());
        assert_eq!(app.input, "/");
        assert!(app.pending_path_picker.is_none());
    }

    #[test]
    fn slash_at_a_path_token_in_text_still_opens_the_picker() {
        let mut app = app();
        typed(&mut app, "cat ");
        typed(&mut app, "/");
        assert!(app.slash_palette.is_none());
        assert_eq!(app.pending_path_picker, Some(crate::path_picker::PathPickerKind::File));
    }

    #[test]
    fn a_second_slash_types_a_literal_one() {
        let mut app = app();
        typed(&mut app, "//etc/hosts");
        assert!(app.slash_palette.is_none());
        assert_eq!(app.input, "/etc/hosts");
    }

    #[test]
    fn enter_runs_the_command_and_sends_nothing() {
        let mut app = app();
        typed(&mut app, "/help");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.help_overlay_visible);
        assert!(app.slash_palette.is_none());
        assert!(app.input.is_empty());
        assert!(app.input_history.is_empty(), "not a message");
        assert!(!app.messages.iter().any(|m| matches!(m, ChatBlock::User(_))));
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[test]
    fn enter_on_a_partial_name_runs_the_highlighted_command() {
        let mut app = app();
        typed(&mut app, "/he");
        assert_eq!(app.slash_matches().first().map(|c| c.name.as_str()), Some("help"));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.help_overlay_visible);
    }

    #[test]
    fn the_russian_layout_runs_the_same_command() {
        let mut app = app();
        typed(&mut app, "/рудз");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.help_overlay_visible);
    }

    #[test]
    fn esc_closes_the_palette_and_clears_the_line() {
        let mut app = app();
        typed(&mut app, "/he");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.slash_palette.is_none());
        assert!(app.input.is_empty());
        assert!(!app.help_overlay_visible);
    }

    #[test]
    fn an_unknown_command_gets_a_hint_and_is_not_sent() {
        let mut app = app();
        typed(&mut app, "/zzz");
        assert!(app.slash_matches().is_empty());
        app.handle_key(key(KeyCode::Enter));
        let hint = last_system(&app);
        assert!(hint.contains("/zzz") && hint.contains("/help"), "{hint}");
        assert!(app.input.is_empty());
        assert!(!app.messages.iter().any(|m| matches!(m, ChatBlock::User(_))));
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[test]
    fn backspacing_the_slash_leaves_the_palette() {
        let mut app = app();
        typed(&mut app, "/h");
        app.handle_key(key(KeyCode::Backspace));
        assert!(app.slash_palette.is_some());
        app.handle_key(key(KeyCode::Backspace));
        assert!(app.slash_palette.is_none());
        assert!(app.input.is_empty());
    }

    #[test]
    fn typing_in_front_of_the_slash_ends_the_palette() {
        let mut app = app();
        typed(&mut app, "/he");
        app.handle_key(key(KeyCode::Home));
        assert!(app.slash_palette_open(), "a cursor move alone keeps it");
        typed(&mut app, "x");
        assert_eq!(app.input, "x/he");
        assert!(app.slash_palette.is_none());
        // Delete of the slash: not drawn even before the next key.
        let mut app = self::app();
        typed(&mut app, "/he");
        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Delete));
        assert!(!app.slash_palette_open());
    }

    #[test]
    fn tab_keeps_the_arguments() {
        let mut app = app();
        typed(&mut app, "/h foo");
        // Arguments after a partial name: nothing matches, Tab does nothing.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/h foo");
        let mut app = self::app();
        typed(&mut app, "/help foo");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/help foo");
    }

    #[test]
    fn a_ctrl_key_ends_the_palette_before_another_overlay() {
        let mut app = app();
        typed(&mut app, "/he");
        app.handle_key(KeyEvent::new(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert!(app.slash_palette.is_none());
        assert!(app.input.is_empty(), "the /… line does not stay as text");
        assert_eq!(app.pending_path_picker, Some(crate::path_picker::PathPickerKind::File));
    }

    #[test]
    fn a_slash_at_the_opening_slash_is_literal_even_with_text_after_it() {
        // `/etc/hosts`, Home, Right, `/`: the escape, not `//etc/hosts`
        // run as the highlighted command.
        let mut app = app();
        typed(&mut app, "/etc/hosts");
        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Right));
        typed(&mut app, "/");
        assert!(app.slash_palette.is_none());
        assert_eq!(app.input, "/etc/hosts");
        // `/he`, Home, `/`: the same.
        let mut app = self::app();
        typed(&mut app, "/he");
        app.handle_key(key(KeyCode::Home));
        typed(&mut app, "/");
        assert!(app.slash_palette.is_none());
        assert_eq!(app.input, "/he");
    }

    #[test]
    fn enter_on_a_double_slash_line_is_never_a_command() {
        let mut app = app();
        typed(&mut app, "/he");
        // A `//` line that got into the palette by an edit.
        app.input = "//he".into();
        app.cursor_pos = 4;
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.help_overlay_visible);
        assert!(app.slash_palette.is_none());
    }

    #[test]
    fn the_palette_belongs_to_its_tab() {
        let mut app = app();
        typed(&mut app, "/he");
        app.new_tab();
        assert!(app.slash_palette.is_none(), "the new tab has its own draft");
        typed(&mut app, "//tmp");
        assert_eq!(app.input, "/tmp");
        app.switch_to_tab(1);
        assert!(app.slash_palette_open(), "back to the tab with the command");
        assert_eq!(app.input, "/he");
        app.switch_to_tab(2);
        assert!(app.slash_palette.is_none());
        assert_eq!(app.input, "/tmp", "the literal draft stays text");
    }

    #[test]
    fn tab_keeps_leading_spaces() {
        let mut app = app();
        typed(&mut app, "/hel");
        app.handle_key(key(KeyCode::Home));
        typed(&mut app, "  ");
        assert!(app.slash_palette_open());
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input, "  /help ");
        assert_eq!(app.cursor_pos, 8);
    }

    #[test]
    fn a_pasted_known_command_opens_the_palette_a_pasted_path_does_not() {
        let mut app = app();
        app.paste_text("/help");
        assert!(app.slash_palette_open());
        app.handle_key(key(KeyCode::Enter));
        assert!(app.help_overlay_visible);
        assert!(app.input_history.is_empty());
        for text in ["/etc/hosts", "/zzz", "cat /etc/hosts"] {
            let mut app = self::app();
            app.paste_text(text);
            assert!(app.slash_palette.is_none(), "{text}");
            assert_eq!(app.input, text);
        }
        // Into a line with text: never a command.
        let mut app = self::app();
        app.input = "see ".into();
        app.cursor_pos = 4;
        app.paste_text("/help");
        assert!(app.slash_palette.is_none());
    }

    #[test]
    fn a_paste_after_deleting_the_slash_is_text() {
        // `/`, Home, Delete, then paste a path: plain text for the agent,
        // not an unknown command.
        let mut app = app();
        typed(&mut app, "/");
        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Delete));
        assert!(app.slash_palette.is_none());
        assert!(app.input.is_empty());
        app.paste_text("/etc/hosts");
        assert!(app.slash_palette.is_none());
        assert_eq!(app.input, "/etc/hosts");
        // A stale palette (set by hand) is dropped by the paste too.
        let mut app = self::app();
        app.slash_palette = Some(SlashPalette::default());
        app.paste_text("/etc/hosts");
        assert!(app.slash_palette.is_none());
        // A paste into an active query stays in it.
        let mut app = self::app();
        typed(&mut app, "/he");
        app.paste_text("lp");
        assert!(app.slash_palette_open());
        assert_eq!(app.input, "/help");
    }

    // ── Built-in commands (#726) ─────────────────────────────────────

    fn run(app: &mut App, line: &str) {
        typed(app, line);
        app.handle_key(key(KeyCode::Enter));
    }

    fn ssh(name: &str) -> filar_core::SshTarget {
        filar_core::SshTarget {
            name: name.into(),
            host: "h".into(),
            port: 22,
            user: "u".into(),
            auth: filar_core::SshAuth::Agent,
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        }
    }

    fn profile(name: &str) -> filar_core::LlmProfile {
        filar_core::LlmProfile {
            name: name.into(),
            model: "m".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        }
    }

    fn cluster_tab(app: &mut App) {
        app.kube = Some(crate::app::KubeTabState {
            target: filar_core::KubeCluster::default(),
            namespace: None,
            connection_id: 1,
            pod: None,
        });
    }

    /// An export folder with two runbooks, the newer written last.
    fn exports(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("filar_slash_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("web-1")).unwrap();
        std::fs::write(dir.join("web-1/old.runbook.md"), "# Old\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("web-1/new.runbook.md"), "# New\n").unwrap();
        dir
    }

    /// What the runner does after a key: open a queued picker.
    fn runner_opens_picker(app: &mut App) {
        if let Some(kind) = app.take_pending_path_picker() {
            app.open_path_picker(kind);
        }
    }

    #[test]
    fn new_and_close_take_the_tab_keys() {
        let mut app = app();
        let tabs = app.tab_indices().len();
        run(&mut app, "/new");
        assert_eq!(app.tab_indices().len(), tabs + 1);
        run(&mut app, "/close");
        assert_eq!(app.tab_indices().len(), tabs);
        assert!(!app.should_quit);
    }

    #[test]
    fn save_and_help_take_their_keys() {
        let mut app = app();
        app.save_tx = None;
        run(&mut app, "/save");
        assert!(app.save_overlay_visible, "Ctrl+S path");
        let mut app = self::app();
        run(&mut app, "/help");
        assert!(app.help_overlay_visible, "F1 path");
    }

    #[test]
    fn a_command_without_arguments_refuses_them() {
        let mut app = app();
        let tabs = app.tab_indices().len();
        run(&mut app, "/new now");
        assert_eq!(app.tab_indices().len(), tabs);
        assert!(last_system(&app).contains("не принимает аргументов"));
    }

    #[test]
    fn host_opens_the_overlay_and_connects_by_name() {
        let mut app = app();
        app.ssh_targets = vec![ssh("web1"), ssh("web10")];
        run(&mut app, "/host");
        assert!(app.host_select_visible, "Ctrl+O path");
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.host_select_visible);
        // `web1` also matches `web10` by substring; the exact name wins.
        run(&mut app, "/host WEB1");
        assert!(!app.host_select_visible, "chosen as Enter would");
        assert_eq!(app.ctrl_o_selection, Some(1));
    }

    #[test]
    fn host_with_an_unknown_name_leaves_the_overlay_on_the_search() {
        let mut app = app();
        app.ssh_targets = vec![ssh("web1")];
        run(&mut app, "/host db9");
        assert!(app.host_select_visible);
        assert_eq!(app.host_select_query, "db9");
        assert!(app.ctrl_o_selection.is_none());
        assert!(last_system(&app).contains("db9"));
    }

    #[test]
    fn profile_switches_by_name_and_checks_it() {
        let mut app = app();
        run(&mut app, "/profile ds");
        assert!(last_system(&app).contains("не настроены"), "{}", last_system(&app));
        app.profiles = vec![profile("glm"), profile("ds")];
        run(&mut app, "/profile DS");
        assert_eq!(app.llm_profile.as_deref(), Some("ds"));
        assert!(last_system(&app).contains("Switched to LLM profile: ds"));
        run(&mut app, "/profile nope");
        assert_eq!(app.llm_profile.as_deref(), Some("ds"));
        assert!(last_system(&app).contains("glm, ds"));
        run(&mut app, "/profile");
        assert!(last_system(&app).contains("Использование"));
    }

    #[test]
    fn profile_prefers_the_exact_name_over_case() {
        let mut app = app();
        app.profiles = vec![profile("ds"), profile("DS")];
        run(&mut app, "/profile DS");
        assert_eq!(app.llm_profile.as_deref(), Some("DS"));
        run(&mut app, "/profile ds");
        assert_eq!(app.llm_profile.as_deref(), Some("ds"));
        // `Ds` names two profiles by case: refused, not a guess.
        run(&mut app, "/profile Ds");
        assert_eq!(app.llm_profile.as_deref(), Some("ds"));
        assert!(last_system(&app).contains("Нет профиля"));
    }

    #[test]
    fn mode_tightens_freely_and_never_opens_wider_than_config() {
        // Started with allowlist (the global mode).
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);
        run(&mut app, "/mode always");
        assert_eq!(app.sessions[app.active].confirm_mode, CommandConfirmMode::Always);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);
        run(&mut app, "/mode never");
        assert_eq!(
            app.sessions[app.active].confirm_mode,
            CommandConfirmMode::Always,
            "refused: looser than config"
        );
        assert!(last_system(&app).contains("config.toml"), "{}", last_system(&app));
        // Back to the configured mode is not looser than config.
        run(&mut app, "/mode allowlist");
        assert_eq!(app.sessions[app.active].confirm_mode, CommandConfirmMode::Allowlist);
        run(&mut app, "/mode maybe");
        assert!(last_system(&app).contains("always, allowlist, explain, never"));
    }

    #[test]
    fn mode_explain_is_the_f2_path_both_ways() {
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);
        run(&mut app, "/mode explain");
        assert_eq!(app.sessions[app.active].confirm_mode, CommandConfirmMode::Explain);
        assert!(app.sessions[app.active].transcript_path.is_some(), "F2 starts a transcript");
        run(&mut app, "/mode always");
        assert_eq!(app.sessions[app.active].confirm_mode, CommandConfirmMode::Always);
        assert!(app.sessions[app.active].transcript_path.is_none(), "F2 ends it");
    }

    #[test]
    fn mode_never_warns_and_the_tag_floor_still_holds() {
        let mut app = App::new("test".into(), CommandConfirmMode::Never);
        app.active_session_mut().confirm_mode = CommandConfirmMode::Always;
        app.sync_confirm_mode();
        run(&mut app, "/mode never");
        assert_eq!(app.confirm_mode, CommandConfirmMode::Never);
        assert!(last_system(&app).contains("без подтверждения"));
        // A prod tag policy keeps its floor over `/mode never`.
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: CommandConfirmMode::Always,
        }];
        cluster_tab(&mut app);
        if let Some(kube) = app.kube.as_mut() {
            kube.target.tags = vec!["prod".into()];
        }
        app.active_session_mut().confirm_mode = CommandConfirmMode::Always;
        app.sync_confirm_mode();
        run(&mut app, "/mode never");
        assert_eq!(app.sessions[app.active].confirm_mode, CommandConfirmMode::Never);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always, "tag floor");
        assert!(last_system(&app).contains("Политика тегов"), "{}", last_system(&app));
    }

    #[test]
    fn runbook_opens_the_runbook_list() {
        let dir = exports("list");
        let mut app = app();
        app.save_dir = Some(dir);
        run(&mut app, "/runbook");
        assert!(app.pending_path_picker.is_some(), "Ctrl+Shift+F path");
        runner_opens_picker(&mut app);
        assert!(app.path_picker_visible);
        assert_eq!(
            app.path_picker_source,
            crate::app::runbook_replay::PickerSource::Runbooks
        );
        assert_eq!(app.runbook_picker.entries.len(), 2);
        assert!(app.take_pending_replay_plan().is_none(), "a list, no plan yet");
    }

    #[test]
    fn replay_asks_for_the_newest_runbooks_plan() {
        let dir = exports("replay");
        let mut app = app();
        app.save_dir = Some(dir);
        app.default_profile_name = "default".into();
        run(&mut app, "/replay");
        runner_opens_picker(&mut app);
        let req = app.take_pending_replay_plan().expect("plan queued");
        assert_eq!(req.name, "web-1/new.runbook.md");
    }

    #[test]
    fn a_picker_asked_for_by_hand_is_not_switched_to_runbooks() {
        let dir = exports("byhand");
        let mut app = app();
        app.save_dir = Some(dir);
        run(&mut app, "/runbook");
        assert!(app.pending_runbook_open.is_some());
        // Ctrl+Shift+D before the runner opened the first request.
        app.handle_key(KeyEvent::new(
            KeyCode::Char('D'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert!(app.pending_runbook_open.is_none());
        runner_opens_picker(&mut app);
        assert_eq!(
            app.path_picker_source,
            crate::app::runbook_replay::PickerSource::Files
        );
    }

    #[test]
    fn runbook_commands_are_refused_in_a_cluster_tab() {
        let mut app = app();
        cluster_tab(&mut app);
        run(&mut app, "/runbook");
        assert!(app.pending_path_picker.is_none());
        assert!(app.pending_runbook_open.is_none());
        assert!(last_system(&app).contains("Ранбуки доступны"));
        run(&mut app, "/replay");
        assert!(app.pending_path_picker.is_none());
    }

    // ── Aliases (#727) ───────────────────────────────────────────────

    fn alias(name: &str, command: &str) -> filar_core::SlashAlias {
        filar_core::SlashAlias {
            name: name.into(),
            command: command.into(),
        }
    }

    #[test]
    fn an_alias_runs_its_builtin_command() {
        let mut app = app();
        app.ssh_targets = vec![ssh("web1")];
        let problems = app.set_slash_aliases(&[alias("web", "/host web1"), alias("rb", "/runbook")]);
        assert!(problems.is_empty(), "{problems:?}");
        typed(&mut app, "/we");
        let rows = app.slash_matches();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].description, "→ /host web1");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.ctrl_o_selection, Some(1), "as /host web1");
        assert!(!app.messages.iter().any(|m| matches!(m, ChatBlock::User(_))));
    }

    #[test]
    fn an_alias_cannot_open_the_gate_wider_than_config() {
        // Started with allowlist: an alias for `/mode never` meets the same
        // refusal as the command typed by hand.
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);
        assert!(app.set_slash_aliases(&[alias("yolo", "/mode never")]).is_empty());
        run(&mut app, "/yolo");
        assert_eq!(app.sessions[app.active].confirm_mode, CommandConfirmMode::Allowlist);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
        assert!(last_system(&app).contains("config.toml"), "{}", last_system(&app));
        // Typed arguments cannot smuggle another mode in either.
        assert!(app.set_slash_aliases(&[alias("m", "/mode")]).is_empty());
        run(&mut app, "/m never");
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn aliases_that_name_no_builtin_are_left_out_with_a_reason() {
        let mut app = app();
        let problems = app.set_slash_aliases(&[
            alias("host", "/help"),
            alias("web", "/host web1"),
            alias("again", "/web"),
            alias("loud", "/new now"),
        ]);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(app.slash_aliases.len(), 1);
        assert_eq!(app.slash_aliases[0].name, "web");
        // The built-in /host is still the built-in.
        typed(&mut app, "/host");
        let host = crate::slash::find_builtin("host").map(|c| c.description);
        assert_eq!(app.slash_matches().first().map(|r| r.description.as_str()), host);
    }

    #[test]
    fn a_pasted_alias_opens_the_palette() {
        let mut app = app();
        app.set_slash_aliases(&[alias("rb", "/runbook")]);
        app.paste_text("/rb");
        assert!(app.slash_palette_open());
    }

    #[test]
    fn tab_completes_the_highlighted_name() {
        let mut app = app();
        typed(&mut app, "/hel");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/help ");
        assert!(app.slash_palette.is_some());
    }
}
