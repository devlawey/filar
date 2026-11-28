//! Read-only audit-journal overlay (#700), opened from help (F1, then A).
//!
//! Shows the recent records newest-first with the issue's line format,
//! a decision filter (`d`), a target substring filter (`t`) and an export
//! of the filtered view (`e`). Nothing here writes to the journal.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::audit_view::{decision_label, format_record_line};

/// Cut a string to at most `width` terminal cells, marking a cut with
/// `...` (ASCII — console fonts may lack `…`, #310).
fn cut_to_width(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    if width <= 3 {
        return ".".repeat(width);
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width - 3 {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str("...");
    out
}

/// Render the audit-journal overlay.
pub(crate) fn render_audit_view(f: &mut Frame, app: &App, area: Rect) {
    let Some(view) = app.audit_view.as_ref() else {
        return;
    };
    let width = area.width.saturating_sub(4).max(20).min(area.width);
    let height = area.height.saturating_sub(2).max(6).min(area.height);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let overlay = Rect::new(x, y, width, height);
    f.render_widget(Clear, overlay);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.accent))
        .style(Style::default().bg(app.theme.bg))
        .title(Span::styled(
            " Audit journal (read-only) ",
            Style::default()
                .fg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(overlay);
    f.render_widget(block, overlay);

    // Fixed rows for the filter line, the status line and the footer —
    // the record list gets what remains, and an empty list never squeezes
    // the footer out (the host-select lesson).
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
    let inner_width = chunks[0].width as usize;

    let filtered = view.filtered();
    let sep = app.theme.glyphs().middle_dot;

    // Row 0: the filters and the record count, or the target input line.
    let filter_line = if let Some(input) = &view.target_input {
        Line::from(vec![
            Span::styled("target filter: ", app.theme.muted()),
            Span::styled(format!("{input}_"), Style::default().fg(app.theme.fg)),
        ])
    } else {
        let decision = view.decision.map(decision_label).unwrap_or("all");
        let target = if view.target_query.is_empty() {
            "all"
        } else {
            &view.target_query
        };
        Line::from(Span::styled(
            cut_to_width(
                &format!(
                    "decision: {decision}  target: {target}  ({}/{})",
                    filtered.len(),
                    view.records.len()
                ),
                inner_width,
            ),
            app.theme.muted(),
        ))
    };
    f.render_widget(Paragraph::new(filter_line), chunks[0]);

    // Row 1: load state and export state side by side — a load problem
    // must not hide an export in flight or its outcome (#700 review).
    let mut parts: Vec<(String, Style)> = Vec::new();
    if view.loading {
        parts.push(("loading...".to_string(), app.theme.muted()));
    } else if let Some(err) = &view.load_error {
        parts.push((format!("load problem: {err}"), app.theme.warning_fg()));
    }
    if view.exporting {
        parts.push(("exporting...".to_string(), app.theme.muted()));
    } else if let Some(status) = &view.export_status {
        let style = if status.starts_with("Exported") {
            app.theme.success_fg()
        } else {
            app.theme.warning_fg()
        };
        parts.push((status.clone(), style));
    }
    if !parts.is_empty() {
        let mut spans: Vec<Span> = Vec::new();
        let mut left = inner_width;
        // With both parts present the export part's share is reserved
        // first: a long load error (it names the journal file) must not
        // eat the whole row and hide the export again (#700 review).
        let mut budgets: Vec<usize> = vec![inner_width; parts.len()];
        if parts.len() == 2 && inner_width > 2 {
            let avail = inner_width - 2;
            let load_w = parts[0].0.width();
            let export_w = parts[1].0.width();
            let export_share = export_w.min((avail / 2).max(avail.saturating_sub(load_w)));
            budgets[0] = avail - export_share;
            budgets[1] = export_share;
        }
        for (i, (text, style)) in parts.iter().enumerate() {
            if i > 0 {
                if left <= 2 {
                    break;
                }
                spans.push(Span::raw("  "));
                left -= 2;
            }
            if left == 0 {
                break;
            }
            let piece = cut_to_width(text, left.min(budgets[i]));
            left = left.saturating_sub(piece.width());
            spans.push(Span::styled(piece, *style));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), chunks[1]);
    }

    // The record rows, newest first from the scroll offset.
    let rows_height = chunks[2].height as usize;
    if view.loading && view.records.is_empty() {
        // The status line already says "loading..."; keep the list quiet.
    } else if filtered.is_empty() {
        let text = if view.records.is_empty() {
            "(no records)"
        } else {
            "(no matches)"
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(text, app.theme.muted()))),
            chunks[2],
        );
    } else {
        let lines: Vec<Line> = filtered
            .iter()
            .skip(view.scroll)
            .take(rows_height)
            .map(|r| {
                let style = match r.decision {
                    filar_core::audit::AuditDecision::Denied => app.theme.danger_fg(),
                    filar_core::audit::AuditDecision::Cancelled => app.theme.warning_fg(),
                    filar_core::audit::AuditDecision::Auto => app.theme.muted(),
                    filar_core::audit::AuditDecision::Approved => Style::default().fg(app.theme.fg),
                };
                Line::from(Span::styled(
                    cut_to_width(&format_record_line(r, sep), inner_width),
                    style,
                ))
            })
            .collect();
        f.render_widget(Paragraph::new(lines), chunks[2]);
    }

    // Footer: the keys, or the input-line hints while typing a filter.
    // On a narrow terminal the longest hint set that fits wins — the
    // close hint is never the part that gets cut.
    let footer = if view.target_input.is_some() {
        "Enter apply  Esc cancel"
    } else {
        const FOOTERS: &[&str] = &[
            "Up/Down scroll  PgUp/PgDn page  d decision  t target  e export  Esc close",
            "Up/Down scroll  d decision  t target  e export  Esc close",
            "d decision  t target  e export  Esc close",
            "e export  Esc close",
            "Esc close",
        ];
        FOOTERS
            .iter()
            .find(|s| s.width() <= inner_width)
            .copied()
            .unwrap_or("Esc close")
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            cut_to_width(footer, inner_width),
            app.theme.muted(),
        ))),
        chunks[3],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_view::AuditViewer;
    use filar_core::audit::{AuditDecision, AuditDecisionSource, AuditRecord, AuditTarget};
    use ratatui::{backend::TestBackend, Terminal};

    fn app_with_view(records: Vec<AuditRecord>) -> App {
        let mut app = App::new("local".into(), filar_core::CommandConfirmMode::Always);
        let mut view = AuditViewer::new(std::path::PathBuf::from("unused"));
        view.records = records;
        view.loading = false;
        app.audit_view = Some(view);
        app
    }

    fn record(decision: AuditDecision, command: &str) -> AuditRecord {
        let mut r = AuditRecord::new(
            "1",
            AuditTarget { kind: "ssh".into(), name: "web-1".into(), host: None, tags: vec![] },
            command,
            decision,
            AuditDecisionSource::User,
        );
        r.ts = "2026-01-02T03:04:05Z".into();
        r
    }

    fn buffer_text(t: &Terminal<TestBackend>) -> String {
        let buf = t.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn overlay_shows_records_filters_and_footer() {
        let app = app_with_view(vec![
            record(AuditDecision::Denied, "rm -rf /srv"),
            record(AuditDecision::Approved, "uptime"),
        ]);
        let mut t = Terminal::new(TestBackend::new(90, 15)).unwrap();
        t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
        let text = buffer_text(&t);
        assert!(text.contains("Audit journal (read-only)"));
        assert!(text.contains("rm -rf /srv"));
        assert!(text.contains("uptime"));
        assert!(text.contains("decision: all"));
        assert!(text.contains("(2/2)"));
        assert!(text.contains("Esc close"), "footer hints must render");
    }

    #[test]
    fn empty_view_keeps_the_footer() {
        let app = app_with_view(vec![]);
        let mut t = Terminal::new(TestBackend::new(60, 10)).unwrap();
        t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
        let text = buffer_text(&t);
        assert!(text.contains("(no records)"));
        assert!(text.contains("Esc close"), "the footer survives an empty list");
    }

    #[test]
    fn narrow_terminal_cuts_rows_without_losing_the_footer() {
        let long = "echo ".to_string() + &"x".repeat(300);
        let app = app_with_view(vec![record(AuditDecision::Approved, &long)]);
        let mut t = Terminal::new(TestBackend::new(40, 10)).unwrap();
        t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
        let text = buffer_text(&t);
        assert!(text.contains("..."), "long rows are cut with a marker");
        assert!(text.contains("Esc close"));
        for line in text.lines() {
            assert!(line.width() <= 40, "row wider than the terminal: {line:?}");
        }
    }

    #[test]
    fn load_problem_does_not_hide_the_export_state() {
        let mut app = app_with_view(vec![record(AuditDecision::Approved, "uptime")]);
        {
            let view = app.audit_view.as_mut().unwrap();
            view.load_error = Some("1 file skipped".into());
            view.exporting = true;
        }
        let mut t = Terminal::new(TestBackend::new(90, 15)).unwrap();
        t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
        let text = buffer_text(&t);
        assert!(text.contains("load problem: 1 file skipped"));
        assert!(text.contains("exporting..."), "export progress stays visible");

        {
            let view = app.audit_view.as_mut().unwrap();
            view.exporting = false;
            view.export_status = Some("Exported: C:\\tmp\\a.jsonl".into());
        }
        t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
        let text = buffer_text(&t);
        assert!(text.contains("load problem: 1 file skipped"));
        assert!(text.contains("Exported:"), "export outcome stays visible");
    }

    #[test]
    fn long_load_error_still_leaves_room_for_the_export_status() {
        let mut app = app_with_view(vec![record(AuditDecision::Approved, "uptime")]);
        {
            let view = app.audit_view.as_mut().unwrap();
            view.load_error = Some("cannot read C:\\journal\\audit-2026-01-02.jsonl".into());
            view.exporting = true;
        }
        let mut t = Terminal::new(TestBackend::new(40, 10)).unwrap();
        t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
        let text = buffer_text(&t);
        assert!(text.contains("exporting..."), "progress survives a long load error");

        // Success and failure outcomes keep their reserved share too.
        for (status, marker) in [
            ("Exported: C:\\tmp\\audit-export-2026.jsonl", "Exported:"),
            ("Export failed: disk full", "Export failed"),
        ] {
            {
                let view = app.audit_view.as_mut().unwrap();
                view.exporting = false;
                view.export_status = Some(status.into());
            }
            t.draw(|f| render_audit_view(f, &app, f.area())).unwrap();
            let text = buffer_text(&t);
            assert!(text.contains(marker), "outcome hidden by the load error: {status}");
            for line in text.lines() {
                assert!(line.width() <= 40, "row wider than the terminal: {line:?}");
            }
        }
    }

    #[test]
    fn cut_to_width_respects_cells_and_marks_the_cut() {
        assert_eq!(cut_to_width("abc", 5), "abc");
        assert_eq!(cut_to_width("abcdef", 5), "ab...");
        assert_eq!(cut_to_width("abcdef", 2), "..");
        assert_eq!(cut_to_width("abcdef", 0), "");
    }
}