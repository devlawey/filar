//! The "password in the chat" window (#752): shown before a message that
//! seems to carry a password is sent. `y` turns the value into a Ctrl+P
//! secret, `n` sends the message as typed, `Esc` returns to editing.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::App;

/// Text of the window body. The value itself is never shown: only its
/// length, so the user can tell which token was taken.
pub(crate) fn body_text(found: usize, lengths: &[usize], next_secret: usize) -> String {
    let what = if found == 1 {
        format!("пароль ({} символов)", lengths.first().copied().unwrap_or(0))
    } else {
        format!("{found} пароля")
    };
    let names = (0..found)
        .map(|i| format!("$FILAR_SECRET_{}", next_secret + i))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Похоже, в сообщении {what}. Пароль из чата уходит модели и остаётся в \
         ленте, истории ввода и экспорте сессии.\n\n\
         y — сохранить как {names} и заменить в сообщении: модель значения не увидит\n\
         n — отправить как есть\n\
         Esc — вернуться к редактированию"
    )
}

/// The rows of the window body: [`body_text`], or for a low pane (#730) the
/// choices in short with as much of the explanation as fits above them.
fn body_rows(
    found: usize,
    lengths: &[usize],
    next_secret: usize,
    width: usize,
    max_rows: usize,
) -> Vec<String> {
    let wrap = |text: &str| -> Vec<String> {
        text.split('\n')
            .flat_map(|p| {
                if p.is_empty() {
                    vec![String::new()]
                } else {
                    crate::ui::help::wrap_words(p, width)
                }
            })
            .collect()
    };
    let text = body_text(found, lengths, next_secret);
    let rows = wrap(&text);
    if rows.len() <= max_rows {
        return rows;
    }
    let choices = wrap("y — заменить на секрет\nn — отправить как есть\nEsc — вернуться к правке");
    let mut rows = wrap(text.split('\n').next().unwrap_or_default());
    let room = max_rows.saturating_sub(choices.len());
    if rows.len() > room {
        rows.truncate(room);
        if let Some(last) = rows.last_mut() {
            while last.chars().count() + 2 > width {
                last.pop();
            }
            last.push_str(" …");
        }
    }
    rows.extend(choices);
    rows
}

/// Render the window above everything else.
pub(crate) fn render_chat_password(f: &mut Frame, app: &App, area: Rect) {
    let Some(pending) = &app.pending_chat_password else {
        return;
    };
    let lengths: Vec<usize> = pending
        .found
        .iter()
        .map(|pw| pw.value(&pending.text).chars().count())
        .collect();
    let width = 72u16.min(area.width.saturating_sub(4)).max(30);
    let inner_width = width.saturating_sub(2).max(1) as usize;
    let rows = body_rows(
        pending.found.len(),
        &lengths,
        app.secret_counter + 1,
        inner_width,
        area.height.saturating_sub(2) as usize,
    );
    let height = (rows.len() as u16 + 2).min(area.height).max(5);
    let overlay = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width.min(area.width),
        height,
    );
    let color = app.theme.warning;
    f.render_widget(Clear, overlay);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(app.theme.bg))
        .title(Span::styled(
            " Пароль в сообщении ",
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(overlay);
    f.render_widget(block, overlay);
    let fg = app.theme.fg_style();
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|row| Line::from(Span::styled(row, fg)))
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_names_the_variable_and_never_the_value() {
        let text = body_text(1, &[12], 3);
        assert!(text.contains("$FILAR_SECRET_3"), "{text}");
        assert!(text.contains("12 символов"), "{text}");
        assert!(text.contains("y —") && text.contains("n —") && text.contains("Esc"));
    }

    #[test]
    fn a_low_pane_keeps_every_choice() {
        for max_rows in [8, 5] {
            let rows = body_rows(1, &[12], 1, 32, max_rows);
            assert!(rows.len() <= max_rows);
            let all = rows.join("\n");
            assert!(all.contains("Похоже"), "{all}");
            assert!(all.contains("y —") && all.contains("n —") && all.contains("Esc —"), "{all}");
            assert!(rows.iter().all(|r| r.chars().count() <= 32), "{all}");
        }
    }

    #[test]
    fn body_lists_every_variable_for_several_passwords() {
        let text = body_text(2, &[6, 8], 1);
        assert!(text.contains("$FILAR_SECRET_1, $FILAR_SECRET_2"), "{text}");
    }
}
