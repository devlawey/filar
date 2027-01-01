//! UI rendering for the TUI.
//!
//! The layout is:
//! ```text
//! ┌─────────────────────────────────────┐
//! │ Status bar: target | mode           │
//! ├─────────────────────────────────────┤
//! │                                     │
//! │ Chat history (scrollable)           │
//! │                                     │
//! ├─────────────────────────────────────┤
//! │ Input field / Confirmation dialog   │
//! ├─────────────────────────────────────┤
//! │ Help bar                            │
//! └─────────────────────────────────────┘
//! ```
//!
//! All colours come from [`Theme`] — no `Color::*` literals exist outside
//! `theme.rs`.

/// Number of lines occupied by interactive-mode "chrome"
/// (status bar + separator + separator + help bar).
pub const INTERACTIVE_CHROME_LINES: u16 = 4;

/// Returns the number of grid rows available for the interactive terminal,
/// given the total terminal height.
pub fn interactive_grid_rows(total_height: u16) -> u16 {
    total_height.saturating_sub(INTERACTIVE_CHROME_LINES)
}

mod bars;
mod audit_view;
mod chat;
mod confirm;
mod file_panels;
mod file_viewer;
mod help;
mod host_select;
mod input;
mod namespace_select;
mod chat_password;
mod debug_confirm;
mod pod_select;
mod path_picker_overlay;
mod replay_preview;
mod replay_window;
pub(crate) use replay_preview::mode_name as confirm_mode_name;
mod save_overlay;
mod session_select;
mod side_panel;
mod slash_palette;
pub mod split;
#[allow(unused_imports)]
pub(crate) use chat::scrollbar_content_len;
pub mod layout_cache;
pub(crate) mod text;
pub(crate) use text::{cell_to_char_col, legacy_source_col, replace_emoji_line};
pub mod theme;

pub use theme::Theme;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::Frame;

use self::text::wrap_text;
use crate::app::split::{SplitOrientation, SplitPane};
use crate::app::{App, AppMode};

/// Compute the input area height based on wrapped input text.
///
/// Grows from 1 to `max_lines` (5) as the user types multi-line input.
/// Only applies in Normal mode with non-empty input.
fn input_height(app: &App, term_width: u16, max_lines: u16) -> u16 {
    const PROMPT_WIDTH: u16 = 2; // "❯ " or "$ "

    if app.mode != AppMode::Normal || app.input.is_empty() {
        return 1;
    }
    let inner_width = term_width.saturating_sub(PROMPT_WIDTH).max(1) as usize;
    let wrapped = wrap_text(&app.input, inner_width);
    wrapped.len().min(max_lines as usize) as u16
}

/// Vertical margin of a centred window: `wanted`, less in a low pane (#730),
/// so that at least 8 rows are left — borders, a search line, a footer and
/// some rows to choose from.
fn overlay_v_margin(area: Rect, wanted: u16) -> u16 {
    wanted.min(area.height.saturating_sub(8) / 2)
}

/// Most rows the input line grows to.
const MAX_INPUT_LINES: u16 = 5;

/// How a session is drawn into its area.
#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    /// The whole terminal, tab bar included.
    Full,
    /// The pane of a split with the keys (#730).
    Focused,
    /// The other pane: no app-wide overlays, side panel or cursor.
    Unfocused,
    /// The focused pane by itself: the terminal is too small for two.
    Alone,
}

impl View {
    /// Whether the area has its own help bar: two visible panes share one
    /// below them (#814).
    fn has_help_bar(self) -> bool {
        matches!(self, View::Full | View::Alone)
    }
}

/// Render the entire UI.
pub fn render(f: &mut Frame, app: &mut App) {
    let area = f.area();
    app.frame_area = area;
    let Some(split) = app.active_split().copied() else {
        render_session(f, app, area, View::Full);
        return;
    };
    let tab_bar = app.tab_bar_visible();
    if tab_bar && area.height > 0 {
        render_tab_bar(f, app, Rect::new(area.x, area.y, area.width, 1));
    }
    match split::layout_of(app, &split, area) {
        split::SplitLayout::Panes {
            first,
            divider,
            second,
            rule,
            hints,
        } => {
            render_divider(f, app, divider, split.orientation);
            let (own, other, other_sid) = match split.focus {
                SplitPane::First => (first, second, split.second),
                SplitPane::Second => (second, first, split.first),
            };
            // The focused pane last: its cursor and overlays are on top.
            if let Some(idx) = app.find_session_idx(other_sid) {
                let active = std::mem::replace(&mut app.active, idx);
                app.sync_confirm_mode();
                render_session(f, app, other, View::Unfocused);
                app.active = active;
                app.sync_confirm_mode();
            }
            render_session(f, app, own, View::Focused);
            // One help bar, for the pane with the keys (#814).
            bars::render_separator(f, app, rule);
            bars::render_help_bar(f, app, hints);
        }
        split::SplitLayout::TooSmall { notice, pane } => {
            let (w, h) = split::min_split_size(split.orientation, tab_bar);
            // A hidden pane may hold a command waiting for an answer.
            let waits = app
                .other_pane_index()
                .is_some_and(|i| app.sessions[i].mode == AppMode::Confirming);
            let what = if waits {
                "Скрытая панель ждёт подтверждения"
            } else {
                "Вторая панель скрыта"
            };
            let line = Line::styled(
                format!("{what}: нужен терминал {w}×{h}"),
                app.theme.warning_fg(),
            );
            f.render_widget(Paragraph::new(line), notice);
            render_session(f, app, pane, View::Alone);
        }
    }
}

/// The line between two panes.
fn render_divider(f: &mut Frame, app: &App, area: Rect, orientation: SplitOrientation) {
    let ascii = app.theme.glyphs().is_ascii();
    let symbol = match orientation {
        SplitOrientation::Vertical if ascii => "|",
        SplitOrientation::Vertical => "│",
        SplitOrientation::Horizontal if ascii => "-",
        SplitOrientation::Horizontal => "─",
    };
    let style = app.theme.dim();
    let buf = f.buffer_mut();
    for at in area.positions() {
        buf[at].set_symbol(symbol).set_style(style);
    }
}

/// The line under the status bar; in a split it marks the focused pane.
fn render_top_line(f: &mut Frame, app: &App, area: Rect, view: View) {
    if matches!(view, View::Focused | View::Alone) {
        bars::render_focus_line(f, app, area);
    } else {
        bars::render_separator(f, app, area);
    }
}

/// Draw the active session into `area`.
fn render_session(f: &mut Frame, app: &mut App, area: Rect, view: View) {
    if app.mode == AppMode::Interactive {
        render_interactive(f, app, area, view);
        return;
    }

    let split = view != View::Full;
    let (min_feed, max_input) = if split {
        let (min_feed, chrome) = if view.has_help_bar() {
            (split::ALONE_MIN_FEED_ROWS, split::PANE_CHROME_ROWS + 2)
        } else {
            (split::PANE_MIN_FEED_ROWS, split::PANE_CHROME_ROWS)
        };
        let room = area.height.saturating_sub(chrome + min_feed);
        (min_feed, MAX_INPUT_LINES.min(room).max(1))
    } else {
        (8, MAX_INPUT_LINES)
    };
    let in_height = input_height(app, area.width, max_input);
    let has_tabs = !split && app.tab_bar_visible();

    // Layout: optional tab bar (1 line) above the status bar.
    let mut constraints = vec![];
    if has_tabs {
        constraints.push(Constraint::Length(1)); // tab bar
    }
    constraints.extend_from_slice(&[
        Constraint::Length(1),         // status bar
        Constraint::Length(1),         // separator
        Constraint::Min(min_feed),     // chat history
        Constraint::Length(1),         // separator
        Constraint::Length(in_height), // input
    ]);
    if view.has_help_bar() {
        constraints.extend_from_slice(&[
            Constraint::Length(1), // separator
            Constraint::Length(1), // help bar
        ]);
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut idx = 0usize;
    if has_tabs {
        render_tab_bar(f, app, chunks[0]);
        idx += 1;
    }
    bars::render_status_bar(f, app, chunks[idx]);
    render_top_line(f, app, chunks[idx + 1], view);
    // The side panel is one for the app: it stays with the focused pane.
    let (chat_rect, panel_rect) = if view == View::Unfocused {
        (chunks[idx + 2], None)
    } else {
        side_panel_layout(app, chunks[idx + 2], area.width)
    };
    chat::render_chat_history(f, app, chat_rect);
    bars::render_separator(f, app, chunks[idx + 3]);
    let cursor = view != View::Unfocused;
    input::render_input_area(f, app, chunks[idx + 4], cursor);
    if view.has_help_bar() {
        bars::render_separator(f, app, chunks[idx + 5]);
        bars::render_help_bar(f, app, chunks[idx + 6]);
    } else {
        bars::clear_help_bar(app);
    }

    // Side panel (#431): docked beside the feed, or a drawer over it.
    if let Some(rect) = panel_rect {
        side_panel::render_side_panel(f, app, rect);
    }

    // Render confirmation modal on top of chat if in Confirming mode. A pane
    // may be low: there it gets everything under the status bar's separator,
    // the idle input line included.
    if app.mode == AppMode::Confirming {
        let modal = if split {
            app.chat_area.union(chunks[(idx + 5).min(chunks.len() - 1)])
        } else {
            app.chat_area
        };
        confirm::render_confirm_modal(f, app, modal);
    }

    // The slash-command palette (#725), right above its input line.
    if app.mode == AppMode::Normal && app.slash_palette_open() {
        slash_palette::render_slash_palette(f, app, chat_rect);
    }

    if view != View::Unfocused {
        // File panels (Ctrl+G, #535) cover the chat; overlays below draw on top.
        if app.file_panels.is_some() {
            file_panels::render_file_panels(f, app, area);
        }

        // A copy's "file exists" question (#536), panels open or not.
        if app.file_copies.iter().any(|c| c.asking.is_some()) {
            file_panels::render_overwrite(f, app, area);
        }
    }
    render_overlays(f, app, area, view);
}

/// Windows over a session, inside its `area`. Those that belong to the app
/// go with the keys, so only the focused pane draws them.
fn render_overlays(f: &mut Frame, app: &mut App, area: Rect, view: View) {
    // The "password in the chat" window (#752) and the replay step window
    // (#669) belong to the session.
    if view == View::Unfocused {
        if app.pending_chat_password.is_some() {
            chat_password::render_chat_password(f, app, area);
        }
        if app.replay_window_active() {
            replay_window::render_replay_window(f, app, area);
        }
        return;
    }

    // Render help overlay on top of everything if active.
    if app.help_overlay_visible {
        help::render_help_overlay(f, app, area);
    }

    // The read-only audit-journal viewer (#700), opened from help (F1, A).
    if app.audit_view.is_some() {
        audit_view::render_audit_view(f, app, area);
    }

    // Render host-selection overlay on top of everything if active.
    if app.host_select_visible {
        host_select::render_host_select(f, app, area);
    }

    // Namespace selection follows cluster selection and stays above the feed.
    if app.kube_namespace_select.is_some() {
        namespace_select::render_namespace_select(f, app, area);
    }
    // The pod chooser of a cluster tab (#565).
    if app.kube_pod_select.is_some() {
        pod_select::render_pod_select(f, app, area);
    }
    // The debug-container confirmation (#576) — above everything.
    if app.debug_proposal.is_some() {
        debug_confirm::render_debug_confirm(f, app, area);
    }
    // The "password in the chat" window (#752) — above everything.
    if app.pending_chat_password.is_some() {
        chat_password::render_chat_password(f, app, area);
    }

    // Render session-selection overlay on top of everything if active.
    if app.session_select_visible {
        session_select::render_session_select(f, app, area);
    }

    // Render in-TUI path picker (#351).
    if app.path_picker_visible {
        path_picker_overlay::render_path_picker(f, app, area);
    }

    // The replay-plan preview (#668).
    if app.replay_preview.is_some() {
        replay_preview::render_replay_preview(f, app, area);
    }

    // The step window of a runbook replay (#669).
    if app.replay_window_active() {
        replay_window::render_replay_window(f, app, area);
    }

    // Render session-save progress overlay on top of everything if active.
    if app.save_overlay_visible {
        save_overlay::render_save_overlay(f, app, area);
    }
}

/// Split the feed area for the side panel (#431).
///
/// Returns the feed rectangle and, when the panel is visible, the panel's.
/// On a wide terminal the panel docks: the feed narrows to make room, until
/// the panel is closed (#811). On a
/// narrow one the feed keeps its full width and the panel is a drawer drawn
/// over its right edge, only while opened with `^J`.
fn side_panel_layout(app: &App, feed: Rect, term_width: u16) -> (Rect, Option<Rect>) {
    use crate::side_panel::{docks, PanelContent, FLEET_PANEL_WIDTH, SIDE_PANEL_WIDTH};
    if !app
        .side_panel
        .visible(term_width, app.panel_content(), app.panel_has_content())
    {
        return (feed, None);
    }
    let fleet = app.panel_content() == PanelContent::FleetSummary;
    if docks(term_width) {
        let panel = if fleet {
            FLEET_PANEL_WIDTH
        } else {
            SIDE_PANEL_WIDTH
        };
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(20), Constraint::Length(panel)])
            .split(feed);
        return (chunks[0], Some(chunks[1]));
    }
    // Drawer: leave a strip of the feed visible so it reads as an overlay.
    // The fleet's table takes all but that strip — at 80 columns a 40-wide
    // drawer would clamp every value to a stub (#438).
    let wanted = if fleet { feed.width } else { SIDE_PANEL_WIDTH };
    let width = wanted
        .min(feed.width.saturating_sub(8))
        .max(feed.width.min(20));
    let drawer = Rect::new(feed.x + feed.width - width, feed.y, width, feed.height);
    (feed, Some(drawer))
}

/// Render the interactive terminal mode.
fn render_interactive(f: &mut Frame, app: &mut App, area: Rect, view: View) {
    let mut constraints = vec![
        Constraint::Length(1), // status bar
        Constraint::Length(1), // separator
        Constraint::Min(1),    // terminal grid
    ];
    if view.has_help_bar() {
        constraints.extend_from_slice(&[
            Constraint::Length(1), // separator
            Constraint::Length(1), // help bar
        ]);
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    bars::render_status_bar(f, app, chunks[0]);
    render_top_line(f, app, chunks[1], view);

    // Store terminal area for mouse hit-testing in interactive mode.
    app.terminal_area = chunks[2];

    // Render the terminal model grid.
    if let Some(ref term) = app.terminal {
        term.render_with_selection(
            f,
            chunks[2],
            app.selection
                .filter(|s| !s.is_empty())
                .map(|s| s.normalised()),
            app.theme.selection_bg,
            view != View::Unfocused,
        );

        // Scrollbar for scrollback — shown on the right edge of the
        // terminal area when there's history to scroll through.
        let grid_total = term.total_grid_lines();
        let grid_visible = term.rows() as usize;
        let scroll_len = chat::scrollbar_content_len(grid_total, grid_visible);
        if scroll_len > 0 {
            let offset = term.display_offset();
            // display_offset = 0 at bottom (latest output), but ratatui
            // position 0 = top of track. Invert: top-of-history offset
            // maps to position 0, bottom maps to position = scroll_len.
            let mut state = ScrollbarState::default()
                .content_length(scroll_len)
                .viewport_content_length(grid_visible)
                .position(scroll_len.saturating_sub(offset));
            let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_style(app.theme.dim())
                .track_style(app.theme.muted());
            f.render_stateful_widget(sb, chunks[2], &mut state);
        }
    } else {
        let block = Block::default()
            .borders(Borders::ALL)
            .title("Terminal")
            .border_style(Style::default().fg(app.theme.warning));
        let paragraph = Paragraph::new("No terminal active").block(block);
        f.render_widget(paragraph, chunks[2]);
    }

    if view.has_help_bar() {
        bars::render_separator(f, app, chunks[3]);
        bars::render_help_bar(f, app, chunks[4]);
    } else {
        bars::clear_help_bar(app);
    }

    render_overlays(f, app, area, view);
}

/// Render the tab bar — thin strip above the status bar showing each
/// open tab. Only called when [`App::tab_bar_visible`].
fn render_tab_bar(f: &mut Frame, app: &App, area: Rect) {
    let active = app.active_tab_index();
    let mut spans: Vec<Span> = Vec::with_capacity(app.sessions.len() * 4);
    // The fleet layer (#432) is not a numbered tab: it leads the row as its
    // own chip, and tab numbers count ordinary tabs only.
    if let Some((fi, fleet)) = app
        .sessions
        .iter()
        .enumerate()
        .find_map(|(i, s)| s.fleet.as_ref().map(|f| (i, f)))
    {
        let (name, n) = (fleet.group_name(), fleet.len());
        let style = if fi == active {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(format!("[fleet: {name} ({n})]"), style));
    }
    let mut number = 0usize;
    let labels = app.tab_labels();
    for (i, s) in app.sessions.iter().enumerate() {
        // The second pane of a split is not a tab (#728).
        if s.fleet.is_some() || app.is_split_pane(s.id) {
            continue;
        }
        number += 1;
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        // Activity marker: spinner char for agent running, dot for new output,
        // question mark for pending confirmation.
        let marker = if i != active {
            if s.awaiting_confirmation {
                "? "
            } else if s.background_activity {
                // Use a fullwidth bullet to avoid layout jitter between states.
                "\u{25cf} "
            } else if s.has_new {
                "\u{25cb} "
            } else {
                ""
            }
        } else {
            ""
        };
        let label = format!("{}{}. {}", marker, number, labels[i]);
        let style = if i == active {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(label, style));
    }
    let line = Line::from(spans);
    let paragraph = Paragraph::new(line);
    f.render_widget(paragraph, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_op() -> App {
        let mut app = App::new("t".into(), filar_core::CommandConfirmMode::Always);
        app.operations = vec![crate::ops::Operation {
            session: app.sessions[0].id,
            id: "job-1".into(),
            label: "sleep 5".into(),
            about: String::new(),
            hosts: vec![],
        }];
        app
    }

    #[test]
    fn wide_terminal_docks_the_panel_beside_the_feed() {
        let app = app_with_op();
        let feed = Rect::new(0, 2, 160, 30);
        let (chat, panel) = side_panel_layout(&app, feed, 160);
        let panel = panel.expect("docked");
        assert_eq!(chat.width + panel.width, 160);
        assert_eq!(panel.width, crate::side_panel::SIDE_PANEL_WIDTH);
        assert!(
            panel.x >= chat.x + chat.width,
            "panel does not cover the feed"
        );
    }

    #[test]
    fn eighty_columns_keep_the_feed_whole_until_ctrl_j() {
        let mut app = app_with_op();
        let feed = Rect::new(0, 2, 80, 20);
        let (chat, panel) = side_panel_layout(&app, feed, 80);
        assert_eq!(chat, feed);
        assert!(panel.is_none());
        app.side_panel.toggle(app.panel_content());
        let (chat, panel) = side_panel_layout(&app, feed, 80);
        assert_eq!(chat, feed, "drawer overlays, the feed is not reflowed");
        let panel = panel.expect("drawer");
        assert!(panel.width < 80 && panel.x + panel.width == 80);
    }

    #[test]
    fn the_fleet_table_gets_a_wider_panel() {
        let mut app = crate::app::test_fleet_app(crate::app::test_fleet_view());
        let (_, docked) = side_panel_layout(&app, Rect::new(0, 2, 160, 30), 160);
        assert_eq!(
            docked.expect("docked").width,
            crate::side_panel::FLEET_PANEL_WIDTH
        );
        app.side_panel.toggle(app.panel_content());
        let (_, drawer) = side_panel_layout(&app, Rect::new(0, 2, 80, 20), 80);
        assert_eq!(
            drawer.expect("drawer").width,
            72,
            "all but an 8-column strip of the feed"
        );
    }

    #[test]
    fn nothing_to_show_takes_no_space() {
        let app = App::new("t".into(), filar_core::CommandConfirmMode::Always);
        let feed = Rect::new(0, 2, 160, 30);
        assert_eq!(side_panel_layout(&app, feed, 160), (feed, None));
    }

    #[test]
    fn tab_bar_shows_the_fleet_as_a_chip_and_numbers_tabs_only() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = App::new("local".into(), filar_core::CommandConfirmMode::Always);
        app.ssh_targets = vec![filar_core::SshTarget {
            name: "web-1".into(),
            host: "w".into(),
            port: 22,
            user: "u".into(),
            auth: filar_core::SshAuth::Agent,
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: vec!["web".into()],
        }];
        app.host_groups = vec![filar_core::HostGroup {
            name: "web".into(),
            match_tags: vec!["web".into()],
            ..Default::default()
        }];
        app.new_tab();
        app.enter_fleet("web");
        let mut t = Terminal::new(TestBackend::new(80, 1)).unwrap();
        t.draw(|f| render_tab_bar(f, &app, f.area())).unwrap();
        let row: String = (0..80)
            .map(|x| t.backend().buffer()[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            row.starts_with("[fleet: web (1)] 1. local 2. local-2"),
            "{row:?}"
        );
    }

    #[test]
    fn interactive_grid_reserves_four_chrome_lines() {
        assert_eq!(interactive_grid_rows(30), 26);
        assert_eq!(interactive_grid_rows(4), 0);
        assert_eq!(interactive_grid_rows(3), 0); // saturating
    }
}
