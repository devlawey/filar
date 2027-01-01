//! The file viewer of the file panels (F3 in Ctrl+G, #823).

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::file_panels::{first_fitting, pad_to, truncate, truncate_left};
use super::text::display_command;
use crate::file_panels::human_size;
use crate::file_viewer::{Document, FileViewer, ViewState};

/// Draw the viewer over `area`: a header, the text, a line of keys.
pub(crate) fn render_file_viewer(f: &mut Frame, theme: &super::Theme, v: &mut FileViewer, area: Rect) {
    f.render_widget(Clear, area);
    f.render_widget(Block::default().style(Style::default().bg(theme.bg)), area);
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width as usize;
    // On a very low terminal the text goes first, then the header.
    let header = u16::from(area.height >= 2);
    let footer = u16::from(area.height >= 3);
    let body = Rect::new(area.x, area.y + header, area.width, area.height - header - footer);
    v.set_view(width, body.height as usize);

    if header > 0 {
        let info = match &v.state {
            ViewState::Ready(d) => describe(v, d),
            _ => String::new(),
        };
        // The path keeps its end; the facts keep their place.
        let info = truncate(&info, width.saturating_sub(8).max(width / 2));
        let room = width.saturating_sub(info.width());
        let place = display_command(&format!(" {}:{} ", v.label, v.path));
        let line = Line::from(vec![
            Span::styled(
                pad_to(&truncate_left(&place, room), room),
                Style::default().fg(theme.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(info, theme.muted()),
        ]);
        f.render_widget(
            Paragraph::new(line).style(theme.surface_style()),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }

    let lines: Vec<Line> = match &v.state {
        ViewState::Loading { read, total } => {
            let of = if total > read {
                format!(" of {}", human_size((*total).min(crate::file_viewer::VIEW_LIMIT as u64)))
            } else {
                String::new()
            };
            vec![Line::from(Span::styled(
                truncate(&format!("  Reading… {}{of}   Esc cancel", human_size(*read)), width),
                theme.muted(),
            ))]
        }
        ViewState::Failed(why) => super::text::wrap_line(
            &Line::from(Span::styled(
                display_command(&format!("Cannot open the file: {why}")),
                theme.warning_fg(),
            )),
            width,
        ),
        ViewState::Ready(_) if v.row_count() == 0 => {
            vec![Line::from(Span::styled("  (empty file)", theme.muted()))]
        }
        ViewState::Ready(_) => (v.top..v.top + body.height as usize)
            .filter_map(|row| {
                let (text, _) = v.row_text(row)?;
                let hit = v.row_hit(row);
                let plain = Style::default().fg(theme.fg);
                let found = Style::default().fg(theme.bg).bg(theme.accent);
                Some(clip(&text, v.left, width, hit, plain, found, theme.muted()))
            })
            .collect(),
    };
    f.render_widget(Paragraph::new(lines), body);

    if footer > 0 {
        let (text, style) = if let Some(input) = &v.search_input {
            (
                truncate_left(&format!(" Search: {input}_"), width),
                Style::default().fg(theme.accent),
            )
        } else if let Some(m) = &v.message {
            (truncate(&format!(" {m}"), width), theme.warning_fg())
        } else if v.document().is_some() {
            (
                first_fitting(
                    &[
                        " Up/Down PgUp/PgDn Home/End scroll  Left/Right long lines  w wrap  / search  n/N next/previous  F4 edit  F3/Esc close ",
                        " PgUp/PgDn scroll  Left/Right  w wrap  / search  n/N next  F3/Esc close ",
                        " w wrap  / search  n/N next  Esc close ",
                        " / search  Esc ",
                        " Esc ",
                    ],
                    width,
                ),
                theme.muted(),
            )
        } else {
            (truncate(" Esc close ", width), theme.muted())
        };
        f.render_widget(
            Paragraph::new(Span::styled(text, style)),
            Rect::new(area.x, area.y + area.height - 1, area.width, 1),
        );
    }
}

/// `only the first 8.0M of 2.1G  CRLF  line 12/300  4% ` — the facts about the
/// document; what the reader must not miss comes first.
fn describe(v: &FileViewer, d: &Document) -> String {
    let mut parts = Vec::new();
    if d.truncated {
        let of = if d.reported > d.read {
            format!(" of {}", human_size(d.reported))
        } else {
            String::new()
        };
        parts.push(format!("ONLY THE FIRST {}{of}", human_size(d.read)));
    } else {
        parts.push(human_size(d.read));
    }
    if d.is_binary() {
        parts.push("binary".into());
    }
    if d.lossy {
        parts.push("not UTF-8".into());
    }
    if d.bom {
        parts.push("BOM".into());
    }
    if d.crlf {
        parts.push("CRLF".into());
    }
    if !d.is_binary() {
        let (line, lines) = v.line_position();
        parts.push(format!("line {line}/{lines}"));
    }
    if v.left > 0 {
        parts.push(format!("col {}", v.left + 1));
    }
    parts.push(format!("{}% ", v.percent()));
    parts.join("  ")
}

/// Columns `left..left + width` of a row, the match marked. A row that goes on
/// past the edge ends with `>`.
pub(super) fn clip(
    text: &str,
    left: usize,
    width: usize,
    hit: Option<std::ops::Range<usize>>,
    plain: Style,
    found: Style,
    mark: Style,
) -> Line<'static> {
    // Skip to the first visible byte at once where a column is a byte.
    let (skip, mut col) = if text.is_ascii() {
        let s = left.min(text.len());
        (s, s)
    } else {
        (0, 0)
    };
    // (grapheme, its offset, its width) of the visible part.
    let mut cells: Vec<(&str, usize, usize)> = Vec::new();
    let mut used = 0;
    let mut more = false;
    for (o, g) in text[skip..].grapheme_indices(true) {
        let w = g.width();
        if col < left {
            col += w;
            // A wide character cut by the left edge leaves its right half.
            for _ in left..col {
                cells.push((" ", skip + o, 1));
                used += 1;
            }
            continue;
        }
        if used + w > width {
            more = true;
            break;
        }
        cells.push((g, skip + o, w));
        used += w;
    }
    if more {
        while used + 1 > width {
            match cells.pop() {
                Some((_, _, w)) => used -= w,
                None => break,
            }
        }
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_found = false;
    for (g, o, _) in cells {
        let is_found = hit
            .as_ref()
            .is_some_and(|h| o < h.end && o + g.len().max(1) > h.start);
        if is_found != run_found && !run.is_empty() {
            let style = if run_found { found } else { plain };
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        run_found = is_found;
        run.push_str(g);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, if run_found { found } else { plain }));
    }
    if more {
        spans.push(Span::styled(
            format!("{}>", " ".repeat(width.saturating_sub(used + 1))),
            mark,
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_panels::Side;
    use ratatui::{backend::TestBackend, Terminal};
    use std::sync::Arc;

    fn viewer(state: ViewState) -> FileViewer {
        let (mut v, _) =
            FileViewer::new(Side::Right, "web1".into(), "/etc/app/server.conf".into(), 1);
        v.state = state;
        v
    }

    fn ready(bytes: &[u8], reported: u64, truncated: bool) -> FileViewer {
        viewer(ViewState::Ready(Arc::new(Document::new(
            bytes.to_vec(),
            reported,
            truncated,
            false,
        ))))
    }

    fn draw(v: &mut FileViewer, cols: u16, rows: u16) -> Vec<String> {
        let theme = super::super::Theme::default_dark();
        let mut t = Terminal::new(TestBackend::new(cols, rows)).unwrap();
        t.draw(|f| render_file_viewer(f, &theme, v, f.area())).unwrap();
        let b = t.backend().buffer();
        (0..rows)
            .map(|y| (0..cols).map(|x| b[(x, y)].symbol()).collect())
            .collect()
    }

    fn text_of(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn header_body_and_keys_fit_80_and_160_columns() {
        for cols in [80, 160] {
            let mut v = ready(b"listen 80;\r\nroot /srv;\r\n", 24, false);
            let s = draw(&mut v, cols, 10);
            assert!(s[0].contains("web1:/etc/app/server.conf"), "{}", s[0]);
            assert!(s[0].contains("24  CRLF  line 1/2  100%"), "{}", s[0]);
            assert!(s[1].starts_with("listen 80;"));
            assert!(s[2].starts_with("root /srv;"));
            assert!(s[9].contains("F3/Esc close"), "{}", s[9]);
        }
    }

    #[test]
    fn a_cut_file_says_so_even_when_narrow() {
        let mut v = ready(b"abc", 5 << 30, true);
        for cols in [40, 80] {
            let s = draw(&mut v, cols, 10);
            assert!(s[0].contains("ONLY THE FIRST 3 of 5.0G"), "{}", s[0]);
        }
    }

    #[test]
    fn low_terminals_keep_the_text() {
        let mut v = ready(b"one\ntwo\n", 8, false);
        assert!(draw(&mut v, 80, 1)[0].starts_with("one"));
        assert!(draw(&mut v, 80, 2)[1].starts_with("one"));
        let s = draw(&mut v, 80, 3);
        assert!(s[1].starts_with("one") && s[2].contains("close"));
        draw(&mut v, 1, 1);
    }

    #[test]
    fn loading_failure_empty_and_search_are_shown() {
        let mut v = viewer(ViewState::Loading { read: 2048, total: 4096 });
        assert!(draw(&mut v, 80, 5)[1].contains("2.0K of 4.0K"));
        let mut v = viewer(ViewState::Failed("web1: open /x: permission denied".into()));
        assert!(draw(&mut v, 80, 5)[1].contains("permission denied"));
        let mut v = ready(b"", 0, false);
        assert!(draw(&mut v, 80, 5)[1].contains("(empty file)"));
        v.search_input = Some("abc".into());
        assert!(draw(&mut v, 80, 5)[4].contains("Search: abc_"));
    }

    #[test]
    fn clipping_marks_what_goes_on_and_splits_wide_characters() {
        let st = Style::default();
        let c = |t: &str, left, w| text_of(&clip(t, left, w, None, st, st, st));
        assert_eq!(c("abcdef", 0, 6), "abcdef");
        assert_eq!(c("abcdef", 0, 4), "abc>");
        assert_eq!(c("abcdef", 3, 4), "def");
        assert_eq!(c("漢字漢", 0, 4), "漢 >");
        assert_eq!(c("漢字", 1, 4), " 字");
        assert_eq!(c("абв", 9, 4), "");
    }

    #[test]
    fn the_match_is_highlighted() {
        let hit = Style::default().add_modifier(Modifier::BOLD);
        let st = Style::default();
        let l = clip("a needle b", 0, 20, Some(2..8), st, hit, st);
        assert_eq!(l.spans.len(), 3);
        assert_eq!(l.spans[1].content, "needle");
        assert_eq!(l.spans[1].style, hit);
        // An accent found on its own marks the letter it sits on.
        let l = clip("xe\u{301}", 0, 20, Some(2..4), st, hit, st);
        assert_eq!((l.spans[1].content.as_ref(), l.spans[1].style), ("e\u{301}", hit));
    }
}
