//! Color theme for the TUI.
//!
//! All `Color::*` literals in the `ui` module live here.  Every other
//! submodule references colours exclusively through [`Theme`] fields or
//! the convenience style helpers below.
//!
//! The palette is deliberately restrained — one accent colour and three
//! shades of gray — following `docs/DESIGN_PHILOSOPHY.md` §2 (Единая тема).

use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;

/// Unicode/ASCII glyph set for the TUI.
///
/// Modern terminals (Windows Terminal, detected via `WT_SESSION`) get the
/// full Unicode set; conhost gets ASCII fallbacks so nothing shows as `?`.
///
/// See `docs/DESIGN_PHILOSOPHY.md` §7 (Windows-first, деградация — предусмотрена).
pub struct Glyphs {
    /// Input prompt: `❯` or `>`.
    pub prompt: &'static str,
    /// Vertical gutter for code/output: `│` or `|`.
    pub gutter: &'static str,
    /// Horizontal separator: `─` or `-`.
    pub separator: &'static str,
    /// Approved command status: `✓` or `[ok]`.
    pub success: &'static str,
    /// Denied/failed status: `✗` or `[no]`.
    pub danger: &'static str,
    /// System message bullet: `·` or `-`.
    pub middle_dot: &'static str,
    /// Collapsed arrow: `▸` or `+`.
    pub collapse_arrow: &'static str,
    /// Expanded arrow: `▾` or `-`.
    pub expand_arrow: &'static str,
    /// List bullet: `•` or `*`.
    pub bullet: &'static str,
    /// Target separator in status bar: `▸` or `>`.
    pub target_sep: &'static str,
    /// Filled cell of the context-fill bar in the status bar: `█` or `#`.
    pub bar_full: &'static str,
    /// Empty cell of the context-fill bar in the status bar: `░` or `-`.
    pub bar_empty: &'static str,
    /// Selection cursor in list overlays: `▶` or `>`.
    pub cursor: &'static str,
    /// Marker of the currently active item: `●` or `*`.
    pub current: &'static str,
    /// Up arrow in key hints: `↑` or `^`.
    pub arrow_up: &'static str,
    /// Down arrow in key hints: `↓` or `v`.
    pub arrow_down: &'static str,
    /// Operation/host still running (side panel, #431): `▸` or `>`.
    pub op_running: &'static str,
    /// Operation/host finished cleanly: `✓` or `+`.
    pub op_done: &'static str,
    /// Operation/host failed: `✗` or `!`.
    pub op_failed: &'static str,
    /// Operation/host cancelled: `■` or `~`.
    pub op_cancelled: &'static str,
    /// Fleet summary: the baseline group — `=` in both sets (#438).
    pub fleet_same: &'static str,
    /// Fleet summary: a group that differs from the baseline: `≠` or `!=`.
    pub fleet_differs: &'static str,
    /// Fleet summary: a group of a split fleet (no majority): `≈` or `~`.
    pub fleet_split: &'static str,
    /// Kubernetes target/tool marker: `⎈` or `k8s:` (#575).
    pub kube: &'static str,
    /// Marker of a log query block (#584).
    pub logs: &'static str,
    /// Cluster/namespace separator: `›` or `>` (#575).
    pub kube_namespace_sep: &'static str,
}

impl Glyphs {
    /// Whether this is the legacy ASCII set, compared by value rather than by
    /// the address of a `const` item (#758).
    pub fn is_ascii(&self) -> bool {
        self.gutter == Self::ASCII.gutter
    }

    /// Unicode glyphs for modern terminals.
    pub(crate) const UNICODE: Self = Self {
        prompt: "❯",
        gutter: "│",
        separator: "─",
        success: "✓",
        danger: "✗",
        middle_dot: "·",
        collapse_arrow: "▸",
        expand_arrow: "▾",
        bullet: "•",
        target_sep: "▸",
        bar_full: "█",
        bar_empty: "░",
        cursor: "▶",
        current: "●",
        arrow_up: "↑",
        arrow_down: "↓",
        op_running: "▸",
        op_done: "✓",
        op_failed: "✗",
        op_cancelled: "■",
        fleet_same: "=",
        fleet_differs: "≠",
        fleet_split: "≈",
        kube: "⎈",
        logs: "⌕",
        kube_namespace_sep: "›",
    };

    /// ASCII fallback for conhost and legacy terminals.
    pub(crate) const ASCII: Self = Self {
        prompt: ">",
        gutter: "|",
        separator: "-",
        success: "[ok]",
        danger: "[no]",
        middle_dot: "-",
        collapse_arrow: "+",
        expand_arrow: "-",
        bullet: "*",
        target_sep: ">",
        bar_full: "#",
        bar_empty: "-",
        cursor: ">",
        current: "*",
        arrow_up: "^",
        arrow_down: "v",
        op_running: ">",
        op_done: "+",
        op_failed: "!",
        op_cancelled: "~",
        fleet_same: "=",
        fleet_differs: "!=",
        fleet_split: "~",
        kube: "k8s:",
        logs: "logs:",
        kube_namespace_sep: ">",
    };

    /// Detect terminal capabilities and return the appropriate glyph set.
    ///
    /// Heuristic (cached with `OnceLock`):
    /// - `WT_SESSION` → Windows Terminal (Unicode)
    /// - `TERM_PROGRAM` set (vscode, iTerm, Apple_Terminal, ghostty, WezTerm) → Unicode
    /// - `COLORTERM=truecolor` → modern terminal (Unicode)
    /// - Non-Windows platform → Unicode (modern Linux/macOS terminals support it)
    /// - Fallback on Windows without any of the above → ASCII (conhost)
    pub fn detect() -> &'static Self {
        static UNICODE_OK: OnceLock<bool> = OnceLock::new();
        let unicode_ok = *UNICODE_OK.get_or_init(|| {
            // Windows Terminal
            if std::env::var("WT_SESSION").is_ok() {
                return true;
            }
            // Known modern terminals via TERM_PROGRAM
            if let Ok(tp) = std::env::var("TERM_PROGRAM") {
                if matches!(
                    tp.as_str(),
                    "vscode" | "iTerm.app" | "Apple_Terminal" | "ghostty" | "WezTerm" | "hyper"
                ) {
                    return true;
                }
            }
            // Truecolour support implies Unicode capability
            if std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor") {
                return true;
            }
            // Non-Windows: assume Unicode (modern Linux/macOS terminals)
            !cfg!(windows)
        });
        if unicode_ok {
            &Self::UNICODE
        } else {
            &Self::ASCII
        }
    }
}

/// The colour palette used by every UI element.
///
/// Colours are semantic tokens, not raw values: `accent` means "user /
/// focus", `success` means "agent / approved", and so on.  This makes it
/// trivial to re-skin the whole application by changing a single struct.
pub struct Theme {
    /// Background (usually `Color::Reset` — the terminal's own background).
    pub bg: Color,
    /// Primary text colour.
    pub fg: Color,
    /// Secondary text (gray).
    pub fg_dim: Color,
    /// Most muted text — hints, placeholders, system messages.
    pub fg_muted: Color,
    /// Main accent — user, focus, prompt.  One accent colour for the whole app.
    pub accent: Color,
    /// Success — agent messages, approved commands.
    pub success: Color,
    /// Warning — thinking state, command headers.
    pub warning: Color,
    /// Danger — errors, destructive commands, deny.
    pub danger: Color,
    /// Background of "raised" elements (status bar, help bar).
    pub surface: Color,
    /// Background for mouse text selection.
    pub selection_bg: Color,
}

impl Theme {
    /// The default dark theme — matches the pre-refactor appearance.
    ///
    /// Note: Interactive and PasswordInput modes previously used
    /// `Color::Magenta`; per the design philosophy ("one accent colour")
    /// they now use `accent` (Cyan).  This is the only visible change.
    pub fn default_dark() -> Self {
        Self {
            bg: Color::Reset,
            fg: Color::White,
            fg_dim: Color::Gray,
            fg_muted: Color::DarkGray,
            accent: Color::Cyan,
            success: Color::Green,
            warning: Color::Yellow,
            danger: Color::Red,
            surface: Color::DarkGray,
            selection_bg: Color::DarkGray,
        }
    }

    // ----- Style helpers ---------------------------------------------------

    /// Style for the user's chat header: accent + bold.
    pub fn user_style(&self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    /// Style for the agent's chat header: success + bold.
    pub fn agent_style(&self) -> Style {
        Style::default()
            .fg(self.success)
            .add_modifier(Modifier::BOLD)
    }

    /// Style for error headers: danger + bold.
    pub fn error_style(&self) -> Style {
        Style::default()
            .fg(self.danger)
            .add_modifier(Modifier::BOLD)
    }

    /// Style for command headers: warning + bold.
    pub fn command_style(&self) -> Style {
        Style::default()
            .fg(self.warning)
            .add_modifier(Modifier::BOLD)
    }

    /// Plain danger colour (no bold) — e.g. denied status, warning body text.
    pub fn danger_fg(&self) -> Style {
        Style::default().fg(self.danger)
    }

    /// Plain success colour (no bold) — e.g. approved status.
    pub fn success_fg(&self) -> Style {
        Style::default().fg(self.success)
    }

    /// Plain warning colour (no bold) — e.g. command prefix `> `.
    pub fn warning_fg(&self) -> Style {
        Style::default().fg(self.warning)
    }

    /// Muted text — placeholders, system messages, borders.
    pub fn muted(&self) -> Style {
        Style::default().fg(self.fg_muted)
    }

    /// Dim text — secondary content (help bar).
    pub fn dim(&self) -> Style {
        Style::default().fg(self.fg_dim)
    }

    /// Primary foreground text.
    pub fn fg_style(&self) -> Style {
        Style::default().fg(self.fg)
    }

    /// Status-bar / help-bar surface: surface background + primary text.
    pub fn surface_style(&self) -> Style {
        Style::default().bg(self.surface).fg(self.fg)
    }

    /// Help-bar surface: surface background + dim text.
    pub fn help_bar_style(&self) -> Style {
        Style::default().bg(self.surface).fg(self.fg_dim)
    }

    /// Target-name badge: black text on accent background.
    pub fn target_badge_style(&self) -> Style {
        Style::default().fg(Color::Black).bg(self.accent)
    }

    /// Mode badge: black text on the given mode colour.
    pub fn mode_badge_style(&self, mode_color: Color) -> Style {
        Style::default().fg(Color::Black).bg(mode_color)
    }

    /// Map an [`AppMode`](crate::app::AppMode) to its semantic colour.
    pub fn mode_color(&self, mode: crate::app::AppMode) -> Color {
        use crate::app::AppMode;
        match mode {
            AppMode::Normal => self.success,
            AppMode::Thinking => self.warning,
            AppMode::Confirming => self.danger,
            AppMode::Interactive => self.accent,
            AppMode::PasswordInput => self.accent,
        }
    }

    /// Return the appropriate glyph set for this terminal.
    pub fn glyphs(&self) -> &'static Glyphs {
        Glyphs::detect()
    }

    /// Style for markdown code spans: `fg` on `surface` background.
    pub fn code_span_style(&self) -> Style {
        Style::default().fg(self.fg).bg(self.surface)
    }

    /// Style for markdown bold text: `fg` + bold.
    pub fn bold_style(&self) -> Style {
        Style::default().fg(self.fg).add_modifier(Modifier::BOLD)
    }

    /// Style for markdown headers: `accent` + bold.
    pub fn header_style(&self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppMode;

    #[test]
    fn default_dark_has_expected_colors() {
        let t = Theme::default_dark();
        assert_eq!(t.accent, Color::Cyan);
        assert_eq!(t.success, Color::Green);
        assert_eq!(t.warning, Color::Yellow);
        assert_eq!(t.danger, Color::Red);
        assert_eq!(t.fg, Color::White);
        assert_eq!(t.fg_muted, Color::DarkGray);
        assert_eq!(t.fg_dim, Color::Gray);
    }

    #[test]
    fn mode_color_mapping() {
        let t = Theme::default_dark();
        assert_eq!(t.mode_color(AppMode::Normal), Color::Green);
        assert_eq!(t.mode_color(AppMode::Thinking), Color::Yellow);
        assert_eq!(t.mode_color(AppMode::Confirming), Color::Red);
        // Interactive and PasswordInput both use accent (was Magenta).
        assert_eq!(t.mode_color(AppMode::Interactive), Color::Cyan);
        assert_eq!(t.mode_color(AppMode::PasswordInput), Color::Cyan);
    }

    #[test]
    fn operation_state_glyphs_are_distinct_in_both_sets() {
        for g in [&Glyphs::UNICODE, &Glyphs::ASCII] {
            let set = [g.op_running, g.op_done, g.op_failed, g.op_cancelled];
            for (i, a) in set.iter().enumerate() {
                for b in &set[i + 1..] {
                    assert_ne!(a, b, "states must differ without colour");
                }
            }
        }
    }

    #[test]
    fn ascii_glyph_set_is_pure_ascii() {
        let g = Glyphs::ASCII;
        assert!(g.is_ascii());
        assert!(!Glyphs::UNICODE.is_ascii());
        let fields = [
            g.prompt,
            g.gutter,
            g.separator,
            g.success,
            g.danger,
            g.middle_dot,
            g.collapse_arrow,
            g.expand_arrow,
            g.bullet,
            g.target_sep,
            g.bar_full,
            g.bar_empty,
            g.cursor,
            g.current,
            g.arrow_up,
            g.arrow_down,
            g.op_running,
            g.op_done,
            g.op_failed,
            g.op_cancelled,
            g.kube,
            g.kube_namespace_sep,
        ];
        for f in fields {
            assert!(f.is_ascii(), "ASCII fallback must stay ASCII, got {f:?}");
        }
    }

    #[test]
    fn style_helpers_use_correct_colors() {
        let t = Theme::default_dark();
        // user_style → accent + bold
        let s = t.user_style();
        assert_eq!(s.fg, Some(Color::Cyan));
        assert!(s.add_modifier.contains(Modifier::BOLD));
        // agent_style → success + bold
        let s = t.agent_style();
        assert_eq!(s.fg, Some(Color::Green));
        assert!(s.add_modifier.contains(Modifier::BOLD));
        // muted → fg_muted, no bold
        let s = t.muted();
        assert_eq!(s.fg, Some(Color::DarkGray));
        assert!(!s.add_modifier.contains(Modifier::BOLD));
    }
}
