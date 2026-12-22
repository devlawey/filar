//! The slash-command palette in the input line (#725): `/` at the start of
//! an empty line opens it, the line itself is the query, Enter runs the
//! command. Pure parsing and the registry live in [`crate::slash`].

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use filar_core::ChatBlock;

use super::App;
use crate::slash::{self, SlashAction, SlashCommand};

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

    /// The commands the palette lists for the current input.
    pub(crate) fn slash_matches(&self) -> Vec<&'static SlashCommand> {
        slash::filter(&self.input)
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

    /// The highlighted command, if the filter left any.
    fn selected_slash_command(&self) -> Option<&'static SlashCommand> {
        let matches = self.slash_matches();
        let selected = self.slash_palette.as_ref().map_or(0, |p| p.selected);
        matches.get(selected.min(matches.len().saturating_sub(1))).copied()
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
        let cmd = typed
            .as_deref()
            .and_then(slash::find)
            .or_else(|| self.selected_slash_command());
        self.close_slash_palette(true);
        match cmd {
            Some(cmd) => self.run_slash_command(cmd, &args),
            None => {
                let name = typed.unwrap_or_default();
                self.push_message(ChatBlock::System(slash::unknown_hint(&name)));
                self.scroll = 0;
            }
        }
    }

    /// Run a command: it calls the UI path the keys already take.
    pub(crate) fn run_slash_command(&mut self, cmd: &SlashCommand, _args: &str) {
        match cmd.action {
            SlashAction::Help => {
                if !self.help_overlay_visible {
                    self.toggle_help_overlay();
                }
            }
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
        assert_eq!(app.slash_matches().first().map(|c| c.name), Some("help"));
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
        typed(&mut app, "/h");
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

    #[test]
    fn tab_completes_the_highlighted_name() {
        let mut app = app();
        typed(&mut app, "/h");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/help ");
        assert!(app.slash_palette.is_some());
    }
}
