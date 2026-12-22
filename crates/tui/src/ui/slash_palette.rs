//! The slash-command palette (#725), docked at the bottom of the chat,
//! right above the input line that is its query.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::App;
use crate::ui::text::wrap_line;

/// Rows of commands shown at most; the selection scrolls within them.
const MAX_ROWS: usize = 8;

/// Keys named in the palette's footer.
pub(crate) const PALETTE_KEYS: &str = "Enter run · Tab complete · ↑↓ choose · Esc close · // literal /";

/// Draw the palette over the bottom of `chat`.
pub(crate) fn render_slash_palette(f: &mut Frame, app: &App, chat: Rect) {
    let Some(palette) = app.slash_palette.as_ref().filter(|_| app.slash_palette_open()) else {
        return;
    };
    if chat.width < 12 || chat.height < 4 {
        return;
    }
    let matches = app.slash_matches();
    let inner_w = chat.width.saturating_sub(2) as usize;
    let muted = app.theme.muted();
    let selected = palette.selected.min(matches.len().saturating_sub(1));
    let room = (chat.height as usize).saturating_sub(3).clamp(1, MAX_ROWS);
    let first = selected.saturating_sub(room.saturating_sub(1));

    let mut rows: Vec<Line<'static>> = Vec::new();
    if matches.is_empty() {
        rows.push(Line::from(Span::styled(
            "no such command — Enter lists the ones there are",
            app.theme.warning_fg(),
        )));
    }
    for (i, cmd) in matches.iter().enumerate().skip(first).take(room) {
        let mark = if i == selected { "›" } else { " " };
        let name_style = if i == selected {
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(app.theme.fg)
        };
        let mut spans = vec![Span::styled(format!("{mark} /{}", cmd.name), name_style)];
        // An alias shows what it expands to (`→ /host web1`).
        if !cmd.usage.is_empty() {
            spans.push(Span::styled(format!(" {}", cmd.usage), muted));
        }
        spans.push(Span::styled(format!("  {}", cmd.description), muted));
        // One row each: a long description is cut, never wrapped over the
        // next command.
        let line = Line::from(spans);
        let row = wrap_line(&line, inner_w).into_iter().next().unwrap_or(line);
        rows.push(row);
    }
    let footer = wrap_line(&Line::from(Span::styled(PALETTE_KEYS, muted)), inner_w);
    let height = (rows.len() + footer.len() + 2).min(chat.height as usize) as u16;
    let area = Rect::new(chat.x, chat.y + chat.height - height, chat.width, height);
    rows.extend(footer);

    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.accent))
        .style(Style::default().bg(app.theme.bg))
        .title(Span::styled(
            " Commands ",
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
    f.render_widget(Paragraph::new(rows).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use filar_core::CommandConfirmMode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(60, 16)).unwrap();
        t.draw(|f| render_slash_palette(f, app, Rect::new(0, 0, 60, 14)))
            .unwrap();
        let buf = t.backend().buffer().clone();
        (0..16)
            .map(|y| (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn the_palette_lists_commands_and_keys() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        let s = screen(&app);
        assert!(s.contains("Commands"), "{s}");
        assert!(s.contains("› /runbook"), "{s}");
        assert!(s.contains("/mode <always"), "{s}");
        assert!(s.contains("Esc close"), "{s}");
    }

    #[test]
    fn an_unmatched_query_says_so() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for c in "/zzz".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert!(screen(&app).contains("no such command"));
    }

    #[test]
    fn nothing_is_drawn_when_closed() {
        let app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(!screen(&app).contains("Commands"));
    }
}
