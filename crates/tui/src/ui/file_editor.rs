//! The file editor of the file panels (F4 in Ctrl+G, #825).

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::file_panels::{centered, first_fitting, pad_to, truncate, truncate_left};
use super::file_viewer::clip;
use super::text::{display_command, wrap_line};
use crate::file_editor::{Buffer, EditorDialog, EditorState, FileEditor};
use crate::file_panels::human_size;

/// Draw the editor over `area`. `copy_waits`: a copy's question is held back
/// until the editor is closed.
pub(crate) fn render_file_editor(
    f: &mut Frame,
    theme: &super::Theme,
    e: &mut FileEditor,
    copy_waits: bool,
    area: Rect,
) {
    f.render_widget(Clear, area);
    f.render_widget(Block::default().style(Style::default().bg(theme.bg)), area);
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width as usize;
    // On a very low terminal the text goes first, then the messages.
    let footer = u16::from(area.height >= 2);
    let header = u16::from(area.height >= 3);
    let body = Rect::new(area.x, area.y + header, area.width, area.height - header - footer);
    let cursor = e.set_view(width, body.height as usize);

    if header > 0 {
        let modified = e.modified();
        let info = e.buffer().map(|b| describe(b, modified)).unwrap_or_default();
        let info = truncate(&info, width.saturating_sub(8).max(width / 2));
        let room = width.saturating_sub(info.width());
        let place = display_command(&format!(" {} ", e.place()));
        let color = if e.prod { theme.danger } else { theme.accent };
        let info_style = if modified { theme.warning_fg() } else { theme.muted() };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    pad_to(&truncate_left(&place, room), room),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(info, info_style),
            ]))
            .style(theme.surface_style()),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }

    let lines: Vec<Line> = match &e.state {
        EditorState::Loading => vec![Line::from(Span::styled("  Reading…", theme.muted()))],
        EditorState::Failed(why) => wrap_line(
            &Line::from(Span::styled(
                display_command(&format!("Cannot edit the file: {why}")),
                theme.warning_fg(),
            )),
            width,
        ),
        EditorState::Open(b) => (e.top..(e.top + body.height as usize).min(b.line_count()))
            .map(|i| {
                // One column more, so that `clip` sees that the line goes on.
                let (text, hit) = b.display(i, e.left + width + 1, e.hit());
                clip(
                    &text,
                    e.left,
                    width,
                    hit,
                    Style::default().fg(theme.fg),
                    Style::default().fg(theme.bg).bg(theme.accent),
                    theme.muted(),
                )
            })
            .collect(),
    };
    f.render_widget(Paragraph::new(lines), body);

    if footer > 0 {
        let (text, style) = if let Some(input) = &e.search_input {
            (
                truncate_left(&format!(" Search: {input}_"), width),
                Style::default().fg(theme.accent),
            )
        } else if let Some((m, problem)) = &e.message {
            let style = if *problem { theme.warning_fg() } else { theme.muted() };
            (truncate(&format!(" {}", display_command(m)), width), style)
        } else if e.saving.is_some() {
            (
                truncate(" Saving…   Esc cancel", width),
                Style::default().fg(theme.accent),
            )
        } else if copy_waits {
            (
                truncate(" A copy waits for an answer: close the editor to give it", width),
                theme.warning_fg(),
            )
        } else if e.buffer().is_some() {
            (
                first_fitting(
                    &[
                        " F2/Ctrl+S save  Ctrl+Z undo  Ctrl+Y redo  Ctrl+F search  Ctrl+V paste  Ctrl+Home/End top/bottom  F4/Esc close ",
                        " F2/^S save  ^Z undo  ^Y redo  ^F search  ^V paste  F4/Esc close ",
                        " F2 save  ^Z undo  ^F search  Esc close ",
                        " F2 save  Esc ",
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

    if let Some(dialog) = e.dialog.clone() {
        e.dialog_fits = render_dialog(f, theme, e, &dialog, area);
    } else if let (Some((x, y)), None) = (cursor, &e.search_input) {
        if y < body.height as usize {
            f.set_cursor_position((body.x + x as u16, body.y + y as u16));
        }
    }
}

/// `modified  CRLF  1.2K  line 3/40 col 5 ` — the facts about the text.
fn describe(b: &Buffer, modified: bool) -> String {
    let mut parts = Vec::new();
    if modified {
        parts.push("MODIFIED".to_string());
    }
    if b.has_bom() {
        parts.push("BOM".into());
    }
    match b.line_ends() {
        (true, true) => parts.push("mixed line ends".into()),
        (true, false) => parts.push("CRLF".into()),
        _ => {}
    }
    parts.push(human_size(b.size() as u64));
    let (line, col) = b.position();
    parts.push(format!("line {}/{} col {} ", line + 1, b.line_count(), col + 1));
    parts.join("  ")
}

/// Returns whether the whole question fits; if not, it cannot be agreed to.
fn render_dialog(
    f: &mut Frame,
    theme: &super::Theme,
    e: &FileEditor,
    dialog: &EditorDialog,
    area: Rect,
) -> bool {
    let width = 72.min(area.width.saturating_sub(2)).max(1);
    let inner = width.saturating_sub(4).max(1) as usize;
    let plain = Style::default().fg(theme.fg);
    let strong = Style::default()
        .fg(if e.prod { theme.danger } else { theme.accent })
        .add_modifier(Modifier::BOLD);
    let (title, mut lines, keys) = match dialog {
        EditorDialog::Save { changes, closing } => {
            let what = match changes {
                Some((added, removed)) => format!("lines: +{added} -{removed}"),
                None => "more than 1000 lines changed".to_string(),
            };
            (
                if *closing { " Save changes? " } else { " Save? " },
                vec![(what, plain)],
                if *closing {
                    "y/Enter save and close   n discard the changes   Esc back"
                } else {
                    "y/Enter save   Esc back"
                },
            )
        }
        EditorDialog::Changed => (
            " Changed by someone else ",
            vec![(
                "The file changed after it was opened. Overwriting loses that change.".to_string(),
                theme.warning_fg(),
            )],
            "o overwrite   Esc back to the text",
        ),
        EditorDialog::Loss(loss) => (
            " Not everything can be kept ",
            loss.iter().map(|l| (l.clone(), theme.warning_fg())).collect(),
            "y save anyway   Esc back to the text",
        ),
    };
    if e.prod {
        lines.push(("This host is tagged prod.".into(), theme.danger_fg()));
    }
    let mut rows = vec![Line::from(Span::styled(
        truncate_left(&display_command(&e.place()), inner),
        strong,
    ))];
    for (text, style) in lines {
        rows.extend(wrap_line(&Line::from(Span::styled(text, style)), inner));
    }
    let mut keys = wrap_line(&Line::from(Span::styled(keys, theme.muted())), inner);
    let fits = rows.len() + keys.len() + 2 <= area.height as usize;
    if !fits {
        keys = vec![Line::from(Span::styled(
            truncate("Enlarge the terminal to answer   Esc back", inner),
            theme.warning_fg(),
        ))];
    }
    let room = (area.height as usize).saturating_sub(2 + keys.len());
    rows.truncate(room);
    if rows.len() < room {
        rows.push(Line::from(""));
    }
    rows.extend(keys);
    let rect = centered(area, width, (rows.len() + 2) as u16);
    f.render_widget(Clear, rect);
    let border = if e.prod { theme.danger } else { theme.accent };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .style(Style::default().bg(theme.bg))
        .title(title);
    f.render_widget(Paragraph::new(rows).block(block), rect);
    fits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_editor::FileBytes;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};

    fn editor(text: &str, prod: bool) -> FileEditor {
        let (mut e, _) = FileEditor::new("web1".into(), "/etc/app/server.conf".into(), prod, 0, 1);
        e.loaded(String::new(), Ok(FileBytes(text.as_bytes().into())), false);
        e
    }

    fn press(e: &mut FileEditor, code: KeyCode) {
        e.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn draw(e: &mut FileEditor, cols: u16, rows: u16) -> (Vec<String>, (u16, u16)) {
        let theme = super::super::Theme::default_dark();
        let mut t = Terminal::new(TestBackend::new(cols, rows)).unwrap();
        t.draw(|f| render_file_editor(f, &theme, e, false, f.area())).unwrap();
        let at = t.get_cursor_position().unwrap();
        let b = t.backend().buffer();
        let rows = (0..rows)
            .map(|y| (0..cols).map(|x| b[(x, y)].symbol()).collect())
            .collect();
        (rows, (at.x, at.y))
    }

    #[test]
    fn header_text_cursor_and_keys_fit_80_and_160_columns() {
        for cols in [80, 160] {
            let mut e = editor("порт 80\r\nroot\r\n", false);
            press(&mut e, KeyCode::End);
            let (s, cursor) = draw(&mut e, cols, 10);
            assert!(s[0].contains("web1:/etc/app/server.conf"), "{}", s[0]);
            assert!(s[0].contains("CRLF  19  line 1/3 col 8"), "{}", s[0]);
            assert!(!s[0].contains("MODIFIED"));
            assert!(s[1].starts_with("порт 80"));
            assert_eq!(cursor, (7, 1));
            assert!(s[9].contains("save") && s[9].contains("Esc close"), "{}", s[9]);
            press(&mut e, KeyCode::Char('!'));
            assert!(draw(&mut e, cols, 10).0[0].contains("MODIFIED"));
        }
    }

    #[test]
    fn the_question_names_the_file_and_what_changes() {
        let mut e = editor("a\nb\n", true);
        press(&mut e, KeyCode::Char('x'));
        press(&mut e, KeyCode::F(2));
        for (cols, rows) in [(80, 12), (160, 12), (40, 9)] {
            let all = draw(&mut e, cols, rows).0.join("\n");
            for part in ["Save?", "server.conf", "+1 -1", "tagged prod", "y/Enter save", "Esc back"] {
                assert!(all.contains(part), "{cols}x{rows}: no {part}\n{all}");
            }
        }
    }

    #[test]
    fn lost_metadata_is_spelled_out() {
        let mut e = editor("a", false);
        e.dialog = Some(EditorDialog::Loss(vec!["owner 33:33 becomes 0:0".into()]));
        let all = draw(&mut e, 80, 12).0.join("\n");
        assert!(all.contains("owner 33:33 becomes 0:0") && all.contains("y save anyway"));
        assert!(e.dialog_fits);
        // Where the warning does not fit, it cannot be agreed to.
        let all = draw(&mut e, 80, 4).0.join("\n");
        assert!(!all.contains("y save anyway") && all.contains("Enlarge"), "{all}");
        assert!(!e.dialog_fits);
    }

    #[test]
    fn low_and_narrow_terminals_keep_the_text() {
        let mut e = editor(&"word ".repeat(40), false);
        press(&mut e, KeyCode::End);
        for (cols, rows) in [(20, 1), (20, 2), (20, 3), (1, 1)] {
            let (_, (x, y)) = draw(&mut e, cols, rows);
            assert!(x < cols && y < rows);
        }
        e.dialog = Some(EditorDialog::Changed);
        draw(&mut e, 1, 1);
        e.state = EditorState::Failed("it is a binary file — F3 views it".into());
        e.dialog = None;
        assert!(draw(&mut e, 80, 5).0[1].contains("binary file"));
    }
}
