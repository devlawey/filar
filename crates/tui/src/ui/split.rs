//! Geometry of a split tab (#730): where the two panes, the divider, the tab
//! bar and the shared key hints (#814) go, and when the terminal is too small
//! for two panes.

use ratatui::layout::Rect;

use crate::app::split::{SplitOrientation, SplitPane, SplitState};
use crate::app::{App, SessionId};

/// Rows of a pane that are not the feed or the input: the status bar and two
/// separators.
pub(crate) const PANE_CHROME_ROWS: u16 = 3;
/// Fewest feed rows in the focused pane when the terminal has room for it
/// alone: the rest of the rows let a long input stay whole.
pub(crate) const ALONE_MIN_FEED_ROWS: u16 = 4;
/// Rows of a pane that are not its terminal (Ctrl+T): the status bar and the
/// line under it.
const PANE_TERMINAL_CHROME_ROWS: u16 = 2;
/// Rows under both panes: a separator and the one help bar (#814).
const FOOTER_ROWS: u16 = 2;
/// Fewest feed rows in a pane: with the input they hold a confirmation
/// window that shows a short command whole, without scrolling.
pub(crate) const PANE_MIN_FEED_ROWS: u16 = 5;
/// Smallest pane that is still readable: the confirmation window needs 32
/// columns inside it, and the feed, one input row and the chrome 9 rows.
pub const MIN_PANE_WIDTH: u16 = 38;
/// See [`MIN_PANE_WIDTH`].
pub const MIN_PANE_HEIGHT: u16 = PANE_CHROME_ROWS + PANE_MIN_FEED_ROWS + 1;

/// Where a split tab is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitLayout {
    /// Both panes fit.
    Panes {
        /// The first pane: left or top.
        first: Rect,
        /// One column or row between the panes.
        divider: Rect,
        /// The second pane: right or bottom.
        second: Rect,
        /// The separator over the help bar, the whole width.
        rule: Rect,
        /// The help bar of the focused pane, the last row of the screen.
        hints: Rect,
    },
    /// The terminal shrank below two panes: the focused one takes the area
    /// under a one-line notice.
    TooSmall {
        /// The notice row.
        notice: Rect,
        /// The focused pane.
        pane: Rect,
    },
}

/// The terminal size two panes need, with the tab bar if there is one.
pub fn min_split_size(orientation: SplitOrientation, tab_bar: bool) -> (u16, u16) {
    let (width, height) = match orientation {
        SplitOrientation::Vertical => (2 * MIN_PANE_WIDTH + 1, MIN_PANE_HEIGHT),
        SplitOrientation::Horizontal => (MIN_PANE_WIDTH, 2 * MIN_PANE_HEIGHT + 1),
    };
    (width, height + FOOTER_ROWS + u16::from(tab_bar))
}

/// Whether two panes fit into `area`.
pub fn split_fits(orientation: SplitOrientation, tab_bar: bool, area: Rect) -> bool {
    let (width, height) = min_split_size(orientation, tab_bar);
    area.width >= width && area.height >= height
}

/// Lay out a split over the whole terminal `area`. The tab bar, if any, is
/// the first row and belongs to neither pane.
pub fn split_layout(orientation: SplitOrientation, tab_bar: bool, area: Rect) -> SplitLayout {
    let top = u16::from(tab_bar).min(area.height);
    let body = Rect::new(area.x, area.y + top, area.width, area.height - top);
    if !split_fits(orientation, tab_bar, area) {
        let row = body.height.min(1);
        return SplitLayout::TooSmall {
            notice: Rect::new(body.x, body.y, body.width, row),
            pane: Rect::new(body.x, body.y + row, body.width, body.height - row),
        };
    }
    let rows = body.height - FOOTER_ROWS;
    let rule = Rect::new(body.x, body.y + rows, body.width, 1);
    let hints = Rect::new(body.x, body.y + rows + 1, body.width, 1);
    let body = Rect::new(body.x, body.y, body.width, rows);
    match orientation {
        SplitOrientation::Vertical => {
            let left = (body.width - 1).div_ceil(2);
            SplitLayout::Panes {
                rule,
                hints,
                first: Rect::new(body.x, body.y, left, body.height),
                divider: Rect::new(body.x + left, body.y, 1, body.height),
                second: Rect::new(body.x + left + 1, body.y, body.width - left - 1, body.height),
            }
        }
        SplitOrientation::Horizontal => {
            let top = (body.height - 1).div_ceil(2);
            SplitLayout::Panes {
                rule,
                hints,
                first: Rect::new(body.x, body.y, body.width, top),
                divider: Rect::new(body.x, body.y + top, body.width, 1),
                second: Rect::new(body.x, body.y + top + 1, body.width, body.height - top - 1),
            }
        }
    }
}

/// Columns and rows for the interactive terminal of session `sid` when its
/// tab is shown: in its pane, or on the whole terminal.
pub fn terminal_grid_size(app: &App, sid: SessionId, area: Rect) -> (u16, u16) {
    let alone = |area: Rect| (area.width, super::interactive_grid_rows(area.height));
    let Some(split) = app.split.filter(|s| s.first == sid || s.second == sid) else {
        return alone(area);
    };
    match layout_of(app, &split, area) {
        SplitLayout::Panes { first, second, .. } => {
            let pane = if split.first == sid { first } else { second };
            (pane.width, pane.height.saturating_sub(PANE_TERMINAL_CHROME_ROWS))
        }
        SplitLayout::TooSmall { pane, .. } => alone(pane),
    }
}

/// [`split_layout`] of `split` in this app.
pub(crate) fn layout_of(app: &App, split: &SplitState, area: Rect) -> SplitLayout {
    split_layout(split.orientation, app.tab_bar_visible(), area)
}

/// The pane of the tab on screen at a terminal cell; `None` on the divider,
/// the tab bar, or without two visible panes.
pub(crate) fn pane_at(app: &App, col: u16, row: u16) -> Option<SplitPane> {
    let split = app.active_split()?;
    let SplitLayout::Panes { first, second, .. } = layout_of(app, split, app.frame_area) else {
        return None;
    };
    let at = ratatui::layout::Position::new(col, row);
    if first.contains(at) {
        Some(SplitPane::First)
    } else if second.contains(at) {
        Some(SplitPane::Second)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppMode, PendingConfirm};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use filar_core::{ChatBlock, CommandConfirmMode};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    fn split_app(orientation: SplitOrientation) -> App {
        let mut app = App::new("alpha".into(), CommandConfirmMode::Always);
        app.toggle_split(orientation);
        let sid = app.split.unwrap().second;
        let idx = app.find_session_idx(sid).unwrap();
        app.sessions[idx].messages = vec![ChatBlock::System("PANE-TWO".into())];
        app
    }

    fn pending(command: &str) -> PendingConfirm {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        PendingConfirm::new(command.into(), "why".into(), true, tx)
    }

    fn draw(app: &mut App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| crate::ui::render(f, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn text(buf: &Buffer, area: Rect) -> String {
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    fn panes(app: &App, width: u16, height: u16) -> (Rect, Rect, Rect) {
        match layout_of(app, &app.split.unwrap(), Rect::new(0, 0, width, height)) {
            SplitLayout::Panes { first, divider, second, .. } => (first, divider, second),
            other => panic!("no room: {other:?}"),
        }
    }

    #[test]
    fn panes_tile_the_area_in_both_orientations() {
        for (w, h) in [(77, 21), (80, 24), (121, 40), (200, 61)] {
            let area = Rect::new(0, 0, w, h);
            for tab_bar in [false, true] {
                for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
                    let SplitLayout::Panes { first, divider, second, rule, hints } =
                        split_layout(orientation, tab_bar, area)
                    else {
                        assert!(!split_fits(orientation, tab_bar, area));
                        continue;
                    };
                    let body = w * (h - u16::from(tab_bar));
                    assert_eq!(
                        first.area() + divider.area() + second.area() + rule.area() + hints.area(),
                        body
                    );
                    assert_eq!((hints.y, hints.width), (h - 1, w), "the last row, whole");
                    assert!([first, second].iter().all(|p| p.bottom() <= rule.y));
                    assert!(!first.intersects(second));
                    assert!(first.width >= MIN_PANE_WIDTH && second.width >= MIN_PANE_WIDTH);
                    assert!(first.height >= MIN_PANE_HEIGHT && second.height >= MIN_PANE_HEIGHT);
                }
            }
        }
    }

    #[test]
    fn a_standard_terminal_takes_both_orientations() {
        let area = Rect::new(0, 0, 80, 24);
        assert!(split_fits(SplitOrientation::Vertical, true, area));
        assert!(split_fits(SplitOrientation::Horizontal, true, area));
        assert!(!split_fits(SplitOrientation::Vertical, false, Rect::new(0, 0, 76, 24)));
        assert!(!split_fits(SplitOrientation::Horizontal, false, Rect::new(0, 0, 80, 20)));
    }

    #[test]
    fn each_pane_has_its_own_status_feed_and_input() {
        for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
            let mut app = split_app(orientation);
            app.input = "typed-here".into();
            let buf = draw(&mut app, 120, 40);
            let (first, divider, second) = panes(&app, 120, 40);
            let (one, two) = (text(&buf, first), text(&buf, second));
            assert!(one.contains("Connected to: alpha") && !one.contains("PANE-TWO"), "{one}");
            assert!(two.contains("PANE-TWO") && !two.contains("Connected to"), "{two}");
            assert!(one.contains("typed-here") && !two.contains("typed-here"));
            for pane in [&one, &two] {
                assert!(pane.contains("filar") && !pane.contains("F1"), "{pane}");
            }
            // Plain consoles get ASCII lines.
            let bar = match (orientation, app.theme.glyphs().is_ascii()) {
                (SplitOrientation::Vertical, false) => "│",
                (SplitOrientation::Vertical, true) => "|",
                (SplitOrientation::Horizontal, false) => "─",
                (SplitOrientation::Horizontal, true) => "-",
            };
            assert!(text(&buf, divider).lines().all(|l| l.chars().all(|c| c.to_string() == bar)));
        }
    }

    #[test]
    fn the_smallest_split_still_draws_both_inputs() {
        for (orientation, w, h) in [
            (SplitOrientation::Vertical, 77, 11),
            (SplitOrientation::Horizontal, 38, 21),
        ] {
            let mut app = split_app(orientation);
            app.input = "long input ".repeat(40);
            let buf = draw(&mut app, w, h);
            let (first, _, second) = panes(&app, w, h);
            assert!(text(&buf, first).contains("long input"));
            assert!(text(&buf, second).contains("enter your message"));
            assert!(app.sessions[0].chat_area.height >= PANE_MIN_FEED_ROWS);
        }
    }

    #[test]
    fn a_shrunk_terminal_shows_the_focused_pane_and_a_notice() {
        let mut app = split_app(SplitOrientation::Vertical);
        app.focus_split_pane(SplitPane::Second);
        let buf = draw(&mut app, 60, 24);
        let all = text(&buf, Rect::new(0, 0, 60, 24));
        assert!(all.lines().next().unwrap().contains("77×11"), "{all}");
        assert!(all.contains("PANE-TWO") && !all.contains("Connected to"));
        assert!(app.split.is_some(), "the split is kept");
        let buf = draw(&mut app, 120, 24);
        assert!(text(&buf, Rect::new(0, 0, 120, 24)).contains("Connected to: alpha"));
    }

    /// #814 review: the pane left alone keeps the input height it had.
    #[test]
    fn a_long_input_stays_whole_in_a_pane_left_alone() {
        let mut app = split_app(SplitOrientation::Vertical);
        app.input = "x".repeat(250);
        draw(&mut app, 60, 15);
        assert_eq!(app.input_area.height, 5);
        assert_eq!(app.chat_area.height, ALONE_MIN_FEED_ROWS);
    }

    #[test]
    fn opening_or_turning_into_a_too_small_split_is_refused() {
        let mut app = App::new("alpha".into(), CommandConfirmMode::Always);
        draw(&mut app, 60, 30);
        app.toggle_split(SplitOrientation::Vertical);
        assert!(app.split.is_none());
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(m)) if m.contains("77×11")));
        app.toggle_split(SplitOrientation::Horizontal);
        assert!(app.split.is_some());
        app.toggle_split(SplitOrientation::Vertical);
        assert_eq!(app.split.unwrap().orientation, SplitOrientation::Horizontal);
    }

    #[test]
    fn the_feed_is_rewrapped_when_the_split_opens_closes_or_resizes() {
        let mut app = App::new("alpha".into(), CommandConfirmMode::Always);
        app.push_message(ChatBlock::Agent("word ".repeat(60)));
        draw(&mut app, 120, 40);
        let whole = app.layout_cache.lines.len();
        app.toggle_split(SplitOrientation::Vertical);
        draw(&mut app, 120, 40);
        assert_eq!(app.chat_area.width, 60);
        assert!(app.layout_cache.lines.len() > whole);
        draw(&mut app, 90, 40);
        assert_eq!(app.chat_area.width, 45);
        app.close_split();
        app.messages.pop(); // the split's own note
        app.message_rev += 1;
        draw(&mut app, 120, 40);
        assert_eq!(app.layout_cache.lines.len(), whole);
    }

    /// Everything outside `pane` but the shared help bar, for comparing
    /// frames.
    fn outside(buf: &Buffer, pane: Rect) -> Vec<String> {
        buf.area
            .positions()
            .filter(|p| !pane.contains(*p) && p.y + 1 < buf.area.height)
            .map(|p| buf[p].symbol().to_string())
            .collect()
    }

    #[test]
    fn overlays_stay_inside_the_focused_pane() {
        type Open = fn(&mut App);
        let overlays: [(&str, Open); 8] = [
            ("help", |a| a.help_overlay_visible = true),
            ("hosts", |a| a.host_select_visible = true),
            ("sessions", |a| a.session_select_visible = true),
            ("picker", |a| a.path_picker_visible = true),
            ("save", |a| a.save_overlay_visible = true),
            ("files", |a| a.open_file_panels()),
            ("palette", |a| {
                a.input = "/".into();
                a.slash_palette = Some(Default::default());
            }),
            ("confirm", |a| {
                a.pending_confirm = Some(pending("rm -rf /srv/data"));
                a.mode = AppMode::Confirming;
            }),
        ];
        for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
            for pane in [SplitPane::First, SplitPane::Second] {
                // The smallest terminal for the orientation and a roomy one.
                let min = min_split_size(orientation, false);
                for (w, h) in [min, (120, 40)] {
                    for (name, open) in overlays {
                        let mut app = split_app(orientation);
                        app.focus_split_pane(pane);
                        let before = draw(&mut app, w, h);
                        let (first, _, second) = panes(&app, w, h);
                        let own = if pane == SplitPane::First { first } else { second };
                        open(&mut app);
                        let after = draw(&mut app, w, h);
                        assert_eq!(outside(&before, own), outside(&after, own), "{name} {pane:?} {w}x{h}");
                        assert_ne!(text(&before, own), text(&after, own), "{name} is drawn");
                    }
                }
            }
        }
    }

    #[test]
    fn a_confirmation_in_the_smallest_pane_shows_command_and_buttons() {
        for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
            let mut app = split_app(orientation);
            app.pending_confirm = Some(pending("rm -rf /srv/data"));
            app.mode = AppMode::Confirming;
            let (w, h) = min_split_size(orientation, false);
            let buf = draw(&mut app, w, h);
            let (first, ..) = panes(&app, w, h);
            let one = text(&buf, first);
            assert!(one.contains("rm -rf /srv/data"), "{one}");
            assert_eq!(app.confirm_button_areas.len(), 2);
            for (rect, _) in &app.confirm_button_areas {
                assert_eq!(rect.intersection(first), *rect);
            }
        }
    }

    #[test]
    fn a_long_command_can_be_read_whole_in_the_smallest_pane() {
        let args: Vec<String> = (0..30).map(|i| format!("/srv/data-{i:02}")).collect();
        for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
            let mut app = split_app(orientation);
            let command = format!("rm -rf {}", args.join(" "));
            app.pending_confirm = Some(pending(&command));
            app.mode = AppMode::Confirming;
            let (w, h) = min_split_size(orientation, false);
            let mut seen = String::new();
            for _ in 0..80 {
                let buf = draw(&mut app, w, h);
                let one = text(&buf, panes(&app, w, h).0);
                assert!(!one.contains("truncated"), "{one}");
                assert_eq!(app.confirm_button_areas.len(), 2);
                seen.push_str(&one);
                app.handle_key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Down,
                    KeyModifiers::NONE,
                ));
            }
            assert!(seen.contains("WARNING"));
            // 32 columns of window, less the borders.
            for row in crate::ui::confirm::wrapped_rows(&format!("$ {command}"), 30) {
                assert!(seen.contains(row.trim_end()), "{row} was never on screen");
            }
        }
    }

    #[test]
    fn the_host_list_has_rows_to_choose_from_in_the_smallest_pane() {
        let mut app = split_app(SplitOrientation::Horizontal);
        app.host_select_visible = true;
        let (w, h) = min_split_size(SplitOrientation::Horizontal, false);
        let buf = draw(&mut app, w, h);
        let one = text(&buf, panes(&app, w, h).0);
        assert!(one.contains("Select host") && one.contains("Local machine"), "{one}");
    }

    #[test]
    fn the_wheel_feeds_the_terminal_under_the_pointer() {
        let mut app = split_app(SplitOrientation::Vertical);
        let split = app.split.unwrap();
        app.focus_split_pane(SplitPane::Second);
        let mut model = crate::terminal::TerminalModel::new(60, 26);
        model.feed(b"\x1b[?1049h"); // a full-screen program
        app.enter_interactive(model);
        app.focus_split_pane(SplitPane::First);
        draw(&mut app, 121, 30);
        let two = app.find_session_idx(split.second).unwrap();
        let area = app.sessions[two].terminal_area;
        mouse(&mut app, MouseEventKind::ScrollUp, area);
        assert_eq!(app.active, 0);
        assert_eq!(app.take_all_term_input(), vec![(split.second, b"\x1b[A".repeat(3))]);
    }

    fn mouse(app: &mut App, kind: MouseEventKind, at: Rect) {
        app.handle_mouse(MouseEvent {
            kind,
            column: at.x + 2,
            row: at.y,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn a_click_focuses_its_pane_and_the_wheel_scrolls_the_pane_under_it() {
        let mut app = split_app(SplitOrientation::Vertical);
        let two = app.find_session_idx(app.split.unwrap().second).unwrap();
        app.sessions[two].messages =
            (0..80).map(|i| ChatBlock::System(format!("line {i}"))).collect();
        app.sessions[two].message_rev += 1;
        draw(&mut app, 120, 30);

        let feed = app.sessions[two].chat_area;
        mouse(&mut app, MouseEventKind::ScrollUp, feed);
        assert_eq!(app.sessions[two].scroll, 3);
        assert_eq!(app.active, 0, "the wheel does not move the focus");

        let input = app.sessions[two].input_area;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), input);
        assert_eq!(app.active, two);
        assert_eq!(app.split.unwrap().focus, SplitPane::Second);
    }

    #[test]
    fn an_open_overlay_keeps_the_focus_and_the_mouse() {
        let mut app = split_app(SplitOrientation::Vertical);
        draw(&mut app, 120, 30);
        app.path_picker_visible = true;
        let two = app.find_session_idx(app.split.unwrap().second).unwrap();
        let input = app.sessions[two].input_area;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), input);
        assert_eq!(app.active, 0);
    }

    #[test]
    fn a_click_cannot_answer_the_other_panes_confirmation_without_its_buttons() {
        let mut app = split_app(SplitOrientation::Vertical);
        app.pending_confirm = Some(pending("id"));
        app.mode = AppMode::Confirming;
        draw(&mut app, 120, 30);
        let two = app.find_session_idx(app.split.unwrap().second).unwrap();
        let feed = app.sessions[two].chat_area;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), feed);
        assert!(app.sessions[0].pending_confirm.is_some(), "still waiting");
    }

    #[test]
    fn the_focused_pane_is_marked_and_the_way_to_the_other_is_named() {
        for pane in [SplitPane::First, SplitPane::Second] {
            let mut app = split_app(SplitOrientation::Vertical);
            app.focus_split_pane(pane);
            let buf = draw(&mut app, 120, 30);
            let mark = if app.theme.glyphs().is_ascii() { "=" } else { "━" };
            let (first, _, second) = panes(&app, 120, 30);
            assert_eq!(text(&buf, first).contains(mark), pane == SplitPane::First);
            assert_eq!(text(&buf, second).contains(mark), pane == SplitPane::Second);
            assert_eq!(hint_rows(&buf).len(), 1);
            assert!(hint_rows(&buf)[0].contains("Alt+arrows pane"));
        }
        // Not where the key does nothing: one pane on a small terminal.
        let mut app = split_app(SplitOrientation::Vertical);
        let buf = draw(&mut app, 60, 30);
        assert!(!text(&buf, Rect::new(0, 0, 60, 30)).contains("Alt+arrows pane"));
        let mut app = App::new("x".into(), CommandConfirmMode::Always);
        let buf = draw(&mut app, 120, 30);
        assert!(!text(&buf, Rect::new(0, 0, 120, 30)).contains("Alt+arrows"));
    }

    /// The rows of the screen with key hints, wherever they are.
    fn hint_rows(buf: &Buffer) -> Vec<String> {
        text(buf, buf.area)
            .lines()
            .filter(|l| l.contains("F1 help") || l.contains("a/y approve") || l.contains("agent mode"))
            .map(str::to_string)
            .collect()
    }

    /// #814: one help bar for both panes, on the last row, for the pane that
    /// has the keys.
    #[test]
    fn the_help_bar_is_one_and_follows_the_focus() {
        for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
            let mut app = split_app(orientation);
            // The first pane waits for an answer, the second one is typed in.
            app.pending_confirm = Some(pending("id"));
            app.mode = AppMode::Confirming;
            for (pane, own, other) in [
                (SplitPane::First, "a/y approve", "F1 help"),
                (SplitPane::Second, "F1 help", "a/y approve"),
            ] {
                app.focus_split_pane(pane);
                let buf = draw(&mut app, 120, 40);
                assert_eq!(hint_rows(&buf).len(), 1, "{orientation:?}");
                let last = text(&buf, Rect::new(0, 39, 120, 1));
                assert!(last.contains(own) && !last.contains(other), "{last}");
                assert_eq!(app.help_bar_area, Rect::new(0, 39, 120, 1));
                let hidden = app.other_pane_index().unwrap();
                assert!(app.sessions[hidden].helpbar_zones.is_empty());
            }
        }
    }

    #[test]
    fn a_click_on_the_help_bar_acts_on_the_focused_pane() {
        // The top pane has the keys, though the bar is under the bottom one.
        let mut app = split_app(SplitOrientation::Horizontal);
        draw(&mut app, 120, 40);
        let (zone, _) = *app
            .helpbar_zones
            .iter()
            .find(|(_, a)| *a == crate::app::HelpAction::Shell)
            .unwrap();
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), zone);
        assert_eq!(app.split.unwrap().focus, SplitPane::First);
        assert_eq!(app.sessions[0].input, "!");
        let two = app.other_pane_index().unwrap();
        assert!(app.sessions[two].input.is_empty());
    }

    #[test]
    fn the_cursor_is_in_the_focused_pane_only() {
        let mut app = split_app(SplitOrientation::Vertical);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let (first, _, second) = panes(&app, 120, 30);
        let at = terminal.get_cursor_position().unwrap();
        assert!(first.contains(at));
        app.focus_split_pane(SplitPane::Second);
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(second.contains(terminal.get_cursor_position().unwrap()));
    }

    #[test]
    fn terminals_get_the_size_of_their_pane() {
        let app = split_app(SplitOrientation::Vertical);
        let split = app.split.unwrap();
        let area = Rect::new(0, 0, 121, 40);
        assert_eq!(terminal_grid_size(&app, split.first, area), (60, 36));
        assert_eq!(terminal_grid_size(&app, split.second, area), (60, 36));
        // Too small for two: the pane alone, as a tab without a split.
        let small = Rect::new(0, 0, 60, 24);
        assert_eq!(terminal_grid_size(&app, split.first, small), (60, 19));
        // The size told to the shell is the size drawn.
        for orientation in [SplitOrientation::Vertical, SplitOrientation::Horizontal] {
            let mut app = split_app(orientation);
            app.enter_interactive(crate::terminal::TerminalModel::new(60, 26));
            let sid = app.split.unwrap().first;
            for (w, h) in [(121, 40), (120, 31), (60, 24)] {
                draw(&mut app, w, h);
                let drawn = (app.terminal_area.width, app.terminal_area.height);
                assert_eq!(terminal_grid_size(&app, sid, Rect::new(0, 0, w, h)), drawn);
            }
        }
        let plain = App::new("x".into(), CommandConfirmMode::Always);
        assert_eq!(terminal_grid_size(&plain, plain.sessions[0].id, area), (121, 36));
    }

    #[test]
    fn a_terminal_pane_sits_beside_an_agent_pane() {
        let mut app = split_app(SplitOrientation::Vertical);
        app.enter_interactive(crate::terminal::TerminalModel::new(60, 26));
        let buf = draw(&mut app, 121, 30);
        let (first, _, second) = panes(&app, 121, 30);
        assert_eq!(app.terminal_area.width, first.width);
        assert!(text(&buf, second).contains("PANE-TWO"));
        // And the other way round: the unfocused pane is the terminal.
        app.focus_split_pane(SplitPane::Second);
        let buf = draw(&mut app, 121, 30);
        assert!(!text(&buf, first).contains("enter your message"));
        assert!(hint_rows(&buf)[0].contains("F1 help"));
        assert!(text(&buf, second).contains("enter your message"));
    }
}
