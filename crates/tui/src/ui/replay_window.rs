//! The step window of a runbook replay (#669): the checklist, the current
//! step and the agent's verdict, and the keys that decide what comes next.
//!
//! It shows after every step — whatever the confirmation mode — and while a
//! step is the operator's. `Esc` hides it to talk to the agent; Enter on an
//! empty input brings it back.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::runbook_replay::{ReplayPhase, ReplayRun, StepStatus};
use crate::app::App;
use crate::ui::text::wrap_line;

const MAX_WIDTH: u16 = 90;

/// Draw the window over the frame.
pub(crate) fn render_replay_window(f: &mut Frame, app: &App, area: Rect) {
    let Some(run) = app.active_replay() else {
        return;
    };
    let width = MAX_WIDTH.min(area.width.saturating_sub(4)).max(24);
    // Inside the frame, with a row to spare above and below it.
    let room = area.height.saturating_sub(4).max(3) as usize;
    let inner_w = width.saturating_sub(2) as usize;
    // Rows as drawn (wrapped here, no `Wrap` below): the height counts what
    // is on screen, so the keys at the bottom are never cut (#801).
    let lines = window_lines(app, run, room, inner_w);
    let height = (lines.len() as u16 + 2)
        .min(area.height.saturating_sub(2))
        .max(5);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let frame = Rect::new(x, y, width, height);
    f.render_widget(Clear, frame);
    let title = format!(
        " Runbook replay — step {}/{} ",
        (run.current + 1).min(run.plan.steps.len()),
        run.plan.steps.len()
    );
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(app.theme.accent))
                .style(Style::default().bg(app.theme.bg))
                .title(Span::styled(
                    title,
                    Style::default()
                        .fg(app.theme.accent)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        frame,
    );
}

/// The checklist, the current step's state and the keys, in at most `room`
/// rows of `width` cells, already wrapped: the current step and the keys
/// always fit, and a checklist longer than the rest of the room shows the
/// steps around the current one (review). Other steps take one row each,
/// cut with `…`; the current step's title wraps in full (#801).
pub(crate) fn window_lines(
    app: &App,
    run: &ReplayRun,
    room: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let wrap = |lines: Vec<Line<'static>>| -> Vec<Line<'static>> {
        lines.iter().flat_map(|l| wrap_line(l, width)).collect()
    };
    let muted = app.theme.muted();
    let bold = Style::default()
        .fg(app.theme.fg)
        .add_modifier(Modifier::BOLD);
    let total = run.plan.steps.len();
    let current = run.current.min(total.saturating_sub(1));
    let step_line = |i: usize, step: &filar_agent::ReplayStep| -> Line<'static> {
        let status = run.statuses.get(i).copied().unwrap_or(StepStatus::Pending);
        let style = match status {
            StepStatus::Passed | StepStatus::Manual => app.theme.success_fg(),
            StepStatus::Failed => app.theme.danger_fg(),
            StepStatus::Unclear => app.theme.warning_fg(),
            _ if i == run.current => bold,
            _ => muted,
        };
        let cursor = if i == run.current { ">" } else { " " };
        Line::from(Span::styled(
            format!("{cursor} {} {}. {}", status.mark(), step.index, step.title),
            style,
        ))
    };
    let mut current_rows = run
        .plan
        .steps
        .get(current)
        .map_or(1, |s| wrap_line(&step_line(current, s), width).len());
    let head = wrap(vec![Line::from(vec![
        Span::styled(run.name.clone(), bold),
        Span::styled(format!("  · {}", run.target), muted),
    ])]);
    let mut tail = wrap(tail_lines(app, run, usize::MAX));
    // A long multi-line command must not push the keys out of the window
    // (#799 review): it gives up rows first, down to one and a "more" mark.
    // The checklist needs the current step and up to two marks.
    let marks = total.saturating_sub(1).min(2);
    let fits = |tail: &[Line<'static>], current_rows: usize| {
        head.len() + tail.len() + current_rows + marks <= room
    };
    let mut max_cmd = usize::MAX;
    if !fits(&tail, current_rows) {
        // Rows each command line wraps to, counted once (#801 review): the
        // kept prefix is picked by arithmetic, the tail is rebuilt once.
        let cmd_rows = current_command_rows(run, width);
        let n = cmd_rows.len();
        let all: usize = cmd_rows.iter().sum();
        let base = tail.len().saturating_sub(all);
        let mut prefix = 0usize;
        let prefixes: Vec<usize> = cmd_rows
            .iter()
            .map(|r| {
                prefix += r;
                prefix
            })
            .collect();
        // `max` rows keep `max - 1` lines and a "… N more lines" mark.
        for max in (2..n).rev() {
            max_cmd = max;
            let keep = max - 1;
            let mark = wrap_line(&Line::raw(more_lines_mark(n - keep)), width).len();
            if head.len() + base + prefixes[keep - 1] + mark + current_rows + marks <= room {
                break;
            }
        }
        if max_cmd != usize::MAX {
            tail = wrap(tail_lines(app, run, max_cmd));
        }
    }
    // Still too tall on a narrow screen (#801): the step's notes give up
    // their wrap and the spacer row, then the current title — the keys
    // keep every row they need.
    if !fits(&tail, current_rows) {
        tail = compact_tail(tail_lines(app, run, max_cmd), width);
    }
    let cut_current = !fits(&tail, current_rows);
    if cut_current {
        current_rows = 1;
    }
    let mut out = head;
    // Rows for the checklist, counting the current step as one entry.
    let avail = room
        .saturating_sub(out.len() + tail.len() + current_rows.saturating_sub(1))
        .max(1);
    let (from, to) = if total <= avail {
        (0, total)
    } else {
        // Two rows go to the "… earlier" / "… more" marks.
        let shown = avail.saturating_sub(2).max(1);
        let from = run.current.saturating_sub(shown / 2).min(total - shown);
        (from, from + shown)
    };
    if from > 0 {
        out.push(Line::from(Span::styled(
            format!("  … {from} earlier"),
            muted,
        )));
    }
    for (i, step) in run.plan.steps.iter().enumerate().take(to).skip(from) {
        let line = step_line(i, step);
        if i == current && !cut_current {
            out.extend(wrap_line(&line, width));
        } else {
            out.push(cut_line(line, width));
        }
    }
    if to < total {
        out.push(Line::from(Span::styled(
            format!("  … {} more", total - to),
            muted,
        )));
    }
    out.append(&mut tail);
    out
}

/// The tail in as few rows as it can take: no spacer, every line but the
/// keys cut to one row; the keys (the last line) still wrap in full.
fn compact_tail(mut lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let keys = lines.pop();
    let mut out: Vec<Line<'static>> = lines
        .into_iter()
        .filter(|l| l.width() > 0)
        .map(|l| cut_line(l, width))
        .collect();
    if let Some(keys) = keys {
        out.extend(wrap_line(&keys, width));
    }
    out
}

/// One row of at most `width` cells: a longer line ends with `…`.
fn cut_line(line: Line<'static>, width: usize) -> Line<'static> {
    if width <= 1 {
        // No room for a mark: the first row alone.
        return wrap_line(&line, width).into_iter().next().unwrap_or(line);
    }
    let mut rows = wrap_line(&line, width - 1);
    if rows.len() <= 1 || line.width() <= width {
        return line;
    }
    let mut first = rows.swap_remove(0);
    let style = first.spans.last().map(|s| s.style).unwrap_or_default();
    first.spans.push(Span::styled("…", style));
    first
}

/// Rows each line of the current step's command wraps to at `width`, as
/// [`tail_lines`] draws them (empty without a command).
fn current_command_rows(run: &ReplayRun, width: usize) -> Vec<usize> {
    run.plan
        .steps
        .get(run.current.min(run.plan.steps.len().saturating_sub(1)))
        .and_then(|step| step.command.as_deref())
        .map_or_else(Vec::new, |cmd| {
            crate::ui::text::display_command(cmd)
                .split('\n')
                .enumerate()
                .map(|(i, l)| wrap_line(&Line::raw(command_row(i, l)), width).len())
                .collect()
        })
}

/// A displayed command line with its prefix: `$` on the first.
fn command_row(i: usize, line: &str) -> String {
    let prefix = if i == 0 { "  $ " } else { "    " };
    format!("{prefix}{line}")
}

/// The mark under a command cut to fit the window.
fn more_lines_mark(n: usize) -> String {
    format!("    … {n} more lines — full command in the runbook")
}

/// The current step's state and the keys; the command takes at most
/// `max_cmd_rows` rows, the last of them a "… N more lines" mark when cut.
fn tail_lines(app: &App, run: &ReplayRun, max_cmd_rows: usize) -> Vec<Line<'static>> {
    let muted = app.theme.muted();
    let bold = Style::default()
        .fg(app.theme.fg)
        .add_modifier(Modifier::BOLD);
    let mut out = vec![Line::raw("")];
    let Some(step) = run
        .plan
        .steps
        .get(run.current.min(run.plan.steps.len().saturating_sub(1)))
    else {
        return out;
    };
    match run.phase {
        ReplayPhase::Operator => {
            out.push(Line::from(Span::styled(
                if step.needs_secret {
                    "This step needs a <secret>: do it yourself — the agent never fills it in."
                } else {
                    "This step has no command: do it yourself."
                },
                app.theme.warning_fg(),
            )));
            if let Some(cmd) = &step.command {
                // No raw `\n`/`\t` in a span (#799): each line of a
                // multi-line command is its own row.
                let shown = crate::ui::text::display_command(cmd);
                let lines: Vec<&str> = shown.split('\n').collect();
                let keep = if lines.len() > max_cmd_rows {
                    max_cmd_rows.saturating_sub(1).max(1)
                } else {
                    lines.len()
                };
                for (i, l) in lines.iter().take(keep).enumerate() {
                    out.push(Line::from(Span::styled(
                        command_row(i, l),
                        app.theme.command_style(),
                    )));
                }
                if keep < lines.len() {
                    out.push(Line::from(Span::styled(
                        more_lines_mark(lines.len() - keep),
                        muted,
                    )));
                }
            }
            out.push(Line::from(Span::styled(
                "Enter/m done by hand · s skip · q stop · Esc hide",
                muted,
            )));
        }
        _ => {
            let verdict = match &run.verdict {
                Some((v, reason)) => {
                    let word = match v {
                        filar_agent::StepVerdict::Passed => "passed",
                        filar_agent::StepVerdict::Failed => "failed",
                        filar_agent::StepVerdict::Unclear => "unclear",
                    };
                    if reason.is_empty() {
                        format!("Agent: {word}")
                    } else {
                        format!("Agent: {word} — {reason}")
                    }
                }
                None => "Agent: no verdict".to_string(),
            };
            out.push(Line::from(Span::styled(verdict, bold)));
            if !step.expect.is_empty() {
                out.push(Line::from(Span::styled(
                    format!("Look at: {}", step.expect),
                    muted,
                )));
            }
            out.push(Line::from(Span::styled(
                "Enter accept · p passed · f failed · r retry · s skip · m done by hand · q stop · Esc talk",
                muted,
            )));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::runbook_replay::ReplayRun;
    use filar_agent::{ReplayPlan, ReplayStep, StepVerdict};
    use filar_core::CommandConfirmMode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn run(phase: ReplayPhase) -> ReplayRun {
        let step = |index: usize, secret: bool| ReplayStep {
            index,
            title: format!("step {index}"),
            command: Some(if secret {
                "docker login -p <secret>".into()
            } else {
                "df -h".into()
            }),
            expect: "Use%".into(),
            original_safety: None,
            placeholders: vec![],
            needs_secret: secret,
        };
        ReplayRun {
            name: "web-1/a.runbook.md".into(),
            plan: ReplayPlan {
                title: "t".into(),
                symptom: None,
                preconditions: vec![],
                steps: vec![step(1, false), step(2, true)],
                exit_criteria: vec![],
                next_actions: vec![],
            },
            statuses: vec![StepStatus::Passed, StepStatus::Pending],
            current: if phase == ReplayPhase::Operator { 1 } else { 0 },
            phase,
            verdict: Some((StepVerdict::Passed, "41% used".into())),
            notes: vec![String::new(); 2],
            window_open: true,
            target: "local".into(),
            mode: CommandConfirmMode::Always,
            host: None,
        }
    }

    fn screen(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| render_replay_window(f, app, f.area())).unwrap();
        let buf = t.backend().buffer().clone();
        (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn app_with(r: ReplayRun) -> App {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let sid = app.sessions[app.active].id;
        app.replay_runs.insert(sid, r);
        app
    }

    #[test]
    fn a_paused_step_shows_the_checklist_the_verdict_and_the_keys() {
        let app = app_with(run(ReplayPhase::Paused));
        let s = screen(&app);
        for want in [
            "Runbook replay — step 1/2",
            "✓ 1. step 1",
            "· 2. step 2",
            "Agent: passed — 41% used",
            "Enter accept",
            "r retry",
        ] {
            assert!(s.contains(want), "{want:?}:\n{s}");
        }
    }

    #[test]
    fn a_heredoc_operator_command_is_shown_by_lines_and_keeps_the_keys() {
        // #799 review: each line of a multi-line command is its own `Line`
        // with no `\n`/`\t` in a span; a command too long for the window
        // gives up rows so the keys stay on screen.
        let mut r = run(ReplayPhase::Operator);
        let body: String = (1..=40).map(|i| format!("\tkey{i} = v;\n")).collect();
        r.plan.steps[1].command = Some(format!("tee /etc/x << EOF\r\n{body}EOF"));
        let app = app_with(r.clone());
        let lines = window_lines(&app, &r, 60, 78);
        let texts: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(texts.iter().all(|t| !t.chars().any(|c| c.is_control())), "{texts:#?}");
        assert!(texts.iter().any(|t| t == "  $ tee /etc/x << EOF"), "{texts:#?}");
        assert!(texts.iter().any(|t| t.starts_with("            key2 = v;")), "{texts:#?}");
        // A short screen: the command is cut with a mark, the keys stay.
        let lines = window_lines(&app, &r, 15, 78);
        assert!(lines.len() <= 15, "{} rows", lines.len());
        let texts: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(texts.iter().any(|t| t.contains("more lines")), "{texts:#?}");
        assert!(texts.last().is_some_and(|t| t.contains("Enter/m done by hand")), "{texts:#?}");
        let s = screen(&app);
        assert!(s.contains("Enter/m done by hand"), "{s}");
    }

    #[test]
    fn wrapped_rows_never_push_the_keys_out_on_a_narrow_screen() {
        // #801: the height divided the width while the paragraph broke at
        // words; the keys at the bottom were cut. Rows are now wrapped up
        // front and counted as drawn.
        let mut r = run(ReplayPhase::Paused);
        r.plan.steps[0].expect = "Filesystem Size Used Avail Use% Mounted-on /dev/mapper/vg0-root".into();
        r.plan.steps[0].title = "check the root filesystem usage before cleaning anything".into();
        r.verdict = Some((StepVerdict::Passed, "usage of / is 41% which is below the 90% threshold".into()));
        let app = app_with(r.clone());
        for h in [14u16, 16, 30] {
            let mut t = Terminal::new(TestBackend::new(34, h)).unwrap();
            t.draw(|f| render_replay_window(f, &app, f.area())).unwrap();
            let buf = t.backend().buffer().clone();
            let s: String = (0..h)
                .map(|y| (0..34).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n")
                .collect();
            assert!(s.contains("Esc talk"), "height {h}:\n{s}");
        }
        let lines = window_lines(&app, &r, 40, 30);
        assert!(lines.iter().all(|l| l.width() <= 30), "{lines:#?}");
        let text: String = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n")
            .collect();
        assert!(text.contains("anything"), "current step title wraps in full:\n{text}");
    }

    #[test]
    fn an_operator_step_says_it_is_theirs() {
        let app = app_with(run(ReplayPhase::Operator));
        let s = screen(&app);
        assert!(s.contains("needs a <secret>"), "{s}");
        assert!(s.contains("Enter/m done by hand"), "{s}");
        assert!(!s.contains("r retry"), "{s}");
    }

    #[test]
    fn a_long_checklist_keeps_the_current_step_and_the_keys_on_a_short_screen() {
        let mut r = run(ReplayPhase::Operator);
        let template = r.plan.steps[0].clone();
        r.plan.steps = (1..=30)
            .map(|i| ReplayStep {
                index: i,
                title: format!("step {i}"),
                needs_secret: i == 17,
                ..template.clone()
            })
            .collect();
        r.statuses = vec![StepStatus::Pending; 30];
        r.notes = vec![String::new(); 30];
        r.current = 16;
        let app = app_with(r);
        let mut t = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t.draw(|f| render_replay_window(f, &app, f.area())).unwrap();
        let buf = t.backend().buffer().clone();
        let s = (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(s.contains("> · 17. step 17"), "{s}");
        assert!(s.contains("earlier") && s.contains("more"), "{s}");
        assert!(s.contains("Enter/m done by hand"), "{s}");
        assert!(
            s.contains("$ df -h"),
            "the operator's command stays readable: {s}"
        );
    }
}
