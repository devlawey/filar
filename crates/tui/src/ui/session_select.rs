//! Session-selection overlay — modal window for restoring a saved session.
//!
//! Opened via `F3`. Each saved session (`SessionMeta`) takes a row with its
//! date, target/SSH host and LLM profile, and up to two rows with the start
//! of the conversation (#812). Enter restores the selected session; Esc
//! cancels.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::ui::side_panel::fit;
use crate::ui::text::{replace_emoji, sanitize_output, wrap_line};
use crate::ui::theme::Glyphs;
use filar_core::SessionMeta;

const OVERLAY_H_MARGIN: u16 = 4;
const OVERLAY_V_MARGIN: u16 = 3;
/// Most rows of a session's preview.
const PREVIEW_ROWS: usize = 2;
/// Column where a session's text starts: after the cursor.
const INDENT: &str = "   ";
/// Column where the preview starts, under the session's own row.
const PREVIEW_INDENT: &str = "     ";

/// Render the session-selection overlay on top of the current frame.
pub(crate) fn render_session_select(f: &mut Frame, app: &App, area: Rect) {
    render_with_glyphs(f, app, area, app.theme.glyphs());
}

/// Render with an explicit glyph set so tests can pin the ASCII fallback.
fn render_with_glyphs(f: &mut Frame, app: &App, area: Rect, glyphs: &Glyphs) {
    let width = area.width.saturating_sub(2 * OVERLAY_H_MARGIN);
    let inner = width.saturating_sub(2) as usize;

    let mut items: Vec<Vec<Line>> = Vec::new();
    if app.session_select_metas.is_empty() {
        for (text, style) in [
            ("  No saved sessions found.", app.theme.warning_fg()),
            (
                "  Sessions are saved every 30s and on exit (Ctrl+Q).",
                app.theme.muted(),
            ),
        ] {
            items.push(wrap_line(&Line::styled(text, style), inner.max(1)));
        }
    }
    for (i, meta) in app.session_select_metas.iter().enumerate() {
        let cursor = if app.session_select_index == i {
            glyphs.cursor
        } else {
            " "
        };
        items.push(session_rows(app, meta, cursor, inner));
    }

    let rows: usize = items.iter().map(Vec::len).sum();
    let content_height = u16::try_from(rows).unwrap_or(u16::MAX).saturating_add(2);
    let max_height = area
        .height
        .saturating_sub(2 * super::overlay_v_margin(area, OVERLAY_V_MARGIN));
    let height = content_height.min(max_height);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let overlay_area = Rect::new(x, y, width, height);

    f.render_widget(Clear, overlay_area);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.accent))
        .style(Style::default().bg(app.theme.bg))
        .title(Span::styled(
            " Select session (F3) ",
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(footer(glyphs, inner), app.theme.muted()));

    let mut state = ListState::default();
    if !app.session_select_metas.is_empty() {
        state.select(Some(app.session_select_index));
    }

    // The list scrolls by whole sessions, so the selected one is never cut.
    let list = List::new(items.into_iter().map(ListItem::new))
        .block(block)
        .highlight_style(Style::default().bg(app.theme.selection_bg));
    f.render_stateful_widget(list, overlay_area, &mut state);
}

/// The key hint: with words where they fit, the keys alone in a narrow pane.
fn footer(glyphs: &Glyphs, width: usize) -> String {
    let arrows = format!("{}{}", glyphs.arrow_up, glyphs.arrow_down);
    let full = format!(" {arrows} navigate   Enter restore   Esc cancel ");
    if full.width() <= width {
        full
    } else {
        format!(" {arrows}  Enter  Esc ")
    }
}

/// The rows of one session in `width` columns: date, host and profile (the
/// date alone first when they do not fit on one row), then the preview.
fn session_rows(app: &App, meta: &SessionMeta, cursor: &str, width: usize) -> Vec<Line<'static>> {
    let host = plain(meta.ssh_info.as_deref().unwrap_or(&meta.target));
    let profile = plain(meta.llm_profile.as_deref().unwrap_or_default());
    let accent = Style::default().fg(app.theme.accent);
    let date = vec![
        Span::raw(format!(" {cursor} ")),
        Span::styled(
            meta.timestamp.clone(),
            Style::default()
                .fg(app.theme.fg)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    let one_row = INDENT.width()
        + meta.timestamp.width()
        + 2
        + host.width()
        + if profile.is_empty() { 0 } else { 2 + profile.width() };

    let mut rows = Vec::new();
    let mut names = Vec::new();
    let room = if one_row <= width {
        names.extend(date);
        names.push(Span::raw("  "));
        host.width()
    } else {
        rows.push(Line::from(date));
        names.push(Span::raw(INDENT));
        width.saturating_sub(INDENT.width())
    };
    let host = fit(&host, room);
    let used: usize = names.iter().map(Span::width).sum::<usize>() + host.width();
    names.push(Span::styled(host, accent));
    // At least a few columns of the profile, or none of it.
    let left = width.saturating_sub(used + 2);
    if !profile.is_empty() && left >= profile.width().min(4) {
        names.push(Span::raw("  "));
        names.push(Span::styled(fit(&profile, left), app.theme.muted()));
    }
    rows.push(Line::from(names));

    let room = width.saturating_sub(PREVIEW_INDENT.width()).max(1);
    let text = plain(&meta.preview);
    if !text.is_empty() {
        let wrapped = wrap_line(&Line::raw(text), room);
        let cut = wrapped.len() > PREVIEW_ROWS;
        for (i, line) in wrapped.into_iter().take(PREVIEW_ROWS).enumerate() {
            let mut row: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            if cut && i + 1 == PREVIEW_ROWS {
                // `fit` marks the cut when the row is over; make it so.
                row = if row.width() < room {
                    format!("{row}…")
                } else {
                    fit(&format!("{row}…"), room)
                };
            }
            rows.push(Line::from(vec![
                Span::raw(PREVIEW_INDENT),
                Span::styled(row, app.theme.dim()),
            ]));
        }
    }
    rows
}

/// Saved text as it may be drawn: one line, no control characters, nothing
/// the terminal font is known not to have.
fn plain(s: &str) -> String {
    let clean = replace_emoji(&sanitize_output(s));
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use filar_core::CommandConfirmMode;
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

    fn meta(n: usize, host: &str, preview: &str) -> SessionMeta {
        SessionMeta {
            id: n.to_string(),
            timestamp: format!("2026-12-25 16:50:{n:02}"),
            target: "local".into(),
            llm_profile: Some("DeepSeek".into()),
            ssh_info: Some(host.into()),
            model: None,
            api_base_url: None,
            preview: preview.into(),
            fleet_group: None,
            winrm: None,
            net: None,
            db: None,
        }
    }

    fn draw(metas: Vec<SessionMeta>, selected: usize, w: u16, h: u16, glyphs: &Glyphs) -> Buffer {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.session_select_metas = metas;
        app.session_select_index = selected;
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render_with_glyphs(f, &app, f.area(), glyphs))
            .unwrap();
        term.backend().buffer().clone()
    }

    /// Screen rows; the empty cell after a wide character is skipped.
    fn rows(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < buf.area.width {
                    let symbol = buf[(x, y)].symbol();
                    row.push_str(symbol);
                    x += symbol.width().max(1) as u16;
                }
                row
            })
            .collect()
    }

    const LONG: &str = "You: я настраиваю резервное копирование базы на сервере и хочу \
        проверить, что ротация старых копий работает, а место на диске не кончится \
        раньше, чем придёт следующая неделя, и ещё много разных слов после этого";

    #[test]
    fn a_long_preview_takes_two_rows_and_says_it_is_cut() {
        for preview in [LONG.to_string(), format!("You: {}", "資料庫".repeat(80))] {
            let all = rows(&draw(vec![meta(1, "root@host:22", &preview)], 0, 100, 24, &Glyphs::UNICODE));
            let at = all.iter().position(|r| r.contains("16:50:01")).unwrap();
            assert!(all[at].contains("root@host:22  DeepSeek"), "{}", all[at]);
            assert!(all[at + 1].contains("You:"));
            assert!(all[at + 2].contains('…'), "{}", all[at + 2]);
            assert!(all[at + 3].contains('└'), "nothing below: {}", all[at + 3]);
            // The frame is whole: no row ran into it.
            for row in &all[at..at + 3] {
                assert!(row.trim_end().ends_with('│'), "{row}");
            }
        }
    }

    #[test]
    fn a_short_preview_is_whole_and_takes_one_row() {
        let all = rows(&draw(
            vec![meta(1, "h", "You: привет"), meta(2, "h", "")],
            0,
            100,
            24,
            &Glyphs::UNICODE,
        ));
        let at = all.iter().position(|r| r.contains("You: привет")).unwrap();
        assert!(!all[at].contains('…'));
        assert!(all[at + 1].contains("16:50:02"), "no empty preview rows");
        assert!(all[at + 2].contains('└'));
    }

    #[test]
    fn the_window_uses_a_wide_terminal() {
        let all = rows(&draw(vec![meta(1, "h", LONG)], 0, 200, 24, &Glyphs::UNICODE));
        let text = all.join("\n");
        assert!(text.contains("после этого") && !text.contains('…'), "{text}");
    }

    #[test]
    fn ascii_glyphs_have_no_unsupported_marks() {
        let buf = draw(vec![meta(1, "h", "You: hi ▶")], 0, 100, 24, &Glyphs::ASCII);
        let all = rows(&buf);
        assert!(all.iter().any(|r| r.contains(" > 2026-12-25")), "{all:#?}");
        let own = draw(vec![meta(1, "h", "You: hi")], 0, 100, 24, &Glyphs::ASCII);
        let text = rows(&own).join("\n");
        for bad in ['▶', '↑', '↓'] {
            assert!(!text.contains(bad), "{bad}: {text}");
        }
        assert!(text.contains("^v navigate"));
    }

    #[test]
    fn the_selected_session_is_whole_and_highlighted_in_a_long_list() {
        let metas: Vec<_> = (1..=30).map(|n| meta(n, "root@host:22", LONG)).collect();
        for selected in [0, 14, 29] {
            let buf = draw(metas.clone(), selected, 100, 20, &Glyphs::UNICODE);
            let all = rows(&buf);
            let at = all.iter().position(|r| r.contains('▶')).expect("cursor");
            assert!(all[at].contains(&format!("16:50:{:02}", selected + 1)));
            assert!(all[at + 1].contains("You:") && all[at + 2].contains('…'));
            let bg = App::new("x".into(), CommandConfirmMode::Always).theme.selection_bg;
            for y in at..at + 3 {
                assert_eq!(buf[(10, y as u16)].bg, bg, "row {y} belongs to the selection");
            }
        }
    }

    #[test]
    fn a_narrow_pane_and_long_names_lose_nothing_silently() {
        let host = "administrator@very-long-host-name.internal.example.com:22022";
        for (w, h) in [(38, 10), (38, 24), (60, 24)] {
            let all = rows(&draw(vec![meta(1, host, LONG)], 0, w, h, &Glyphs::UNICODE));
            let text = all.join("\n");
            assert!(text.contains("2026-12-25 16:50:01"), "{w}: {text}");
            assert!(text.contains("administrator@"), "{w}: {text}");
            assert!(text.contains("You:") && text.contains("Esc"), "{w}: {text}");
            let at = all.iter().position(|r| r.contains("administrator@")).unwrap();
            assert!(all[at].contains('…') || all[at].contains(host), "{}", all[at]);
            for row in all.iter().filter(|r| r.contains('│')) {
                assert_eq!(row.matches('│').count(), 2, "{w}: {row}");
            }
        }
    }
}
