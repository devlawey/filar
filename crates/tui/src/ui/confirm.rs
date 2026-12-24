//! Modal confirmation dialog with clickable buttons.
//!
//! Rendered as a centered overlay on top of the chat area when the app is in
//! [`Confirming`](crate::app::AppMode::Confirming) mode.  The modal contains:
//! - explanation text (if any),
//! - a destructive warning (if applicable),
//! - the command with `$ ` prefix,
//! - in a fleet (#435), the radius first: `Runs on 12 hosts — l: list`, and
//!   with `l` the host names themselves — seen before Approve, not after,
//! - two buttons: `[ Approve (a) ]` and `[ Deny (d) ]`.
//!
//! The selected button (default: Deny — safe) is highlighted with inverted
//! colours.  Tab / ← / → toggle the selection; Enter activates it.
//! Mouse clicks on a button activate it directly; hover highlights the button
//! (underline) without changing the selection — Enter always activates the
//! keyboard-selected button, preserving the safety default.
//!
//! Long commands/explanations are truncated so the modal never exceeds the
//! available area (avoids ratatui buffer OOB panics — #324).
//!
//! Text is wrapped here, one [`Line`] per terminal row (#608): the rows
//! counted for the modal height are exactly the rows drawn, and a `\n` in an
//! explanation starts a new row instead of being swallowed by a `Span`.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::App;

/// Minimum modal height: top/bottom borders + one content row + buttons.
const MIN_MODAL_HEIGHT: u16 = 4;

/// Red line of a dialog whose command contains a password the user typed
/// in the chat (#752).
pub(crate) const CHAT_PASSWORD_WARNING: &str = "команда содержит пароль, набранный в чате";

/// Render the confirmation modal centered over `area` (typically the chat area).
///
/// Stores button rectangles in [`App::confirm_button_areas`] for hit-testing.
/// The modal is always clamped to `area`; oversized commands are truncated with
/// a visible notice so Approve/Deny remain on-screen.
pub(crate) fn render_confirm_modal(f: &mut Frame, app: &mut App, area: Rect) {
    // Clear previous button areas (populated during this render).
    // NOTE: hovered_button is NOT cleared here — it is transient state set by
    // mouse Moved events and must persist across renders for hover styling.
    app.confirm_button_areas.clear();

    if area.width < 32 || area.height < MIN_MODAL_HEIGHT {
        return;
    }

    let Some(confirm) = &app.pending_confirm else {
        return;
    };

    // Snapshot fields we need so we can drop the borrow before mutating `app`
    // further (button areas). Styles still need `app.theme` later.
    let mut explanation = confirm.explanation.clone();
    let command = confirm.command.clone();
    // A runbook replay step (#669): the step and its rating head the dialog;
    // the runbook's command, when it differs, opens the scrollable body so a
    // long one is never cut off (review).
    let replay = app.replay_confirm_header(&command);
    if let Some((_, Some(runbook))) = &replay {
        explanation = if explanation.is_empty() {
            runbook.clone()
        } else {
            format!("{runbook}\n\n{explanation}")
        };
    }
    let destructive = confirm.destructive;
    // A password the user typed in the chat (#752): warned about in red, and
    // never shown in the dialog itself.
    let chat_password = confirm.chat_password;
    let shown_command = if chat_password {
        app.mask_chat_passwords(&command)
    } else {
        command.clone()
    };
    // Lines stay lines; tabs and control characters never reach a span (#799).
    let shown_command = crate::ui::text::display_command(&shown_command);
    let audit_verdict = confirm.audit_verdict.clone();
    let audit_reason = confirm.audit_reason.clone();
    let audit_model = confirm.audit_model.clone();
    let audit_unavailable = confirm.audit_unavailable;
    let radius = confirm.radius.clone();
    let radius_expanded = confirm.radius_expanded;
    let radius_kind = confirm.radius_kind;
    let radius_context = confirm.radius_context.clone();
    let stage = confirm.stage.clone();
    let kube_fleet = app.in_kube_fleet();
    // Only a cluster tab runs `k8s_*` API tools; a pod tab's commands are
    // shell commands, whatever they are called (#565 review).
    let in_cluster = app.kube.as_ref().is_some_and(|kube| kube.pod.is_none());
    let kubernetes = (in_cluster || kube_fleet)
        && filar_agent::kube_tools::is_kube_tool_name(command.split_whitespace().next().unwrap_or(""));
    let kube_target = app.kube.as_ref().map(|kube| {
        (
            kube.target.name.clone(),
            kube.namespace.clone(),
            kube.target
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("prod")),
        )
    });
    // Pod tab (#565): the target line goes above the command, and a `prod`
    // tag or a tightening tag policy colours the dialog like a destructive
    // command.
    let pod_target = app
        .kube
        .as_ref()
        .and_then(|kube| crate::app::pod_tab::pod_confirm_target_line(kube, app.theme.glyphs()));
    let strict_pod = pod_target.is_some()
        && app.kube.as_ref().is_some_and(|kube| {
            kube.target.tags.iter().any(|tag| tag.eq_ignore_ascii_case("prod"))
                || filar_core::tag_policy_floor(
                    app.global_confirm_mode,
                    &app.tag_policies,
                    &kube.target.tags,
                )
                .is_some()
        });
    // Safety rating (#551) — advisory, separate from the arbiter's audit.
    let safety = app.confirm_safety().map(|score| {
        let text = safety_line_text(score);
        let style = match score.level(app.risk_thresholds) {
            crate::app::SafetyLevel::Safe => app.theme.success_fg(),
            crate::app::SafetyLevel::Warn => app.theme.warning_fg(),
            crate::app::SafetyLevel::Danger => app.theme.danger_fg(),
            crate::app::SafetyLevel::Muted => app.theme.muted(),
        };
        (text, style)
    });

    // `audit_model` holds the arbiter *profile* name from `CommandAudited`
    // (runner passes `LlmProfile.name` as `arbiter_model_name`).
    let session_profile = app.llm_profile.clone();
    let same_as_session = match (audit_model.as_deref(), session_profile.as_deref()) {
        (Some(arb), Some(sess)) => arb == sess,
        (Some(_), None) => false,
        (None, _) => true,
    };
    let session_name = session_profile.clone().unwrap_or_default();

    // --- Estimate modal dimensions ---
    // Minimum width 32 so buttons fit inside borders (30 chars + 2 borders).
    let modal_width = 70u16.min(area.width.saturating_sub(8)).max(32);
    let inner_width = (modal_width.saturating_sub(2)) as usize; // -2 borders

    let command_text = if kubernetes {
        format!("{} {shown_command}", app.theme.glyphs().kube)
    } else {
        format!("$ {shown_command}")
    };
    let explanation_rows = if !explanation.is_empty() {
        estimate_wrapped_rows(&explanation, inner_width)
    } else {
        0
    };
    let audit_rows = audit_display_rows(
        audit_unavailable,
        audit_verdict.as_deref(),
        &audit_reason,
        audit_model.as_deref(),
    );
    let warning_rows = usize::from(destructive) + usize::from(chat_password);
    let safety_rows = safety
        .as_ref()
        .map(|(t, _)| estimate_wrapped_rows(t, inner_width))
        .unwrap_or(0);
    let command_rows = estimate_wrapped_rows(&command_text, inner_width);
    let empty_rows = 1; // separator line before buttons
    // The header line above the command: the fleet radius, or in a pod tab
    // its target. Never truncated away (see `build_modal_lines`).
    let header = stage
        .as_ref()
        .map(|stage| stage_lines(&radius, stage))
        .or_else(|| radius_lines(
            &radius,
            radius_kind,
            radius_context.as_deref(),
            radius_expanded,
        ))
    .or_else(|| pod_target.clone().map(|line| (line, None)))
    // A runbook replay step (#669): which step and its rating in the runbook.
    .or_else(|| replay.clone().map(|(line, _)| (line, None)));
    let radius_rows = match header.clone() {
        None => 0,
        // The pod target may wrap (long contexts such as EKS ARNs), within
        // the same cap `build_modal_lines` applies.
        Some((line, None)) => header_rows(&line, inner_width).len(),
        Some((line, Some(list))) => {
            header_rows(&line, inner_width).len() + estimate_wrapped_rows(&list, inner_width)
        }
    };

    let natural_content = (radius_rows
        + explanation_rows
        + audit_rows
        + safety_rows
        + warning_rows
        + command_rows
        + empty_rows) as u16;
    // +2 borders +1 buttons
    let natural_height = natural_content.saturating_add(3);

    // Clamp to the host area so Rect never extends past the frame buffer.
    let modal_height = natural_height.min(area.height).max(MIN_MODAL_HEIGHT);
    let max_content_rows = modal_height.saturating_sub(3) as usize;

    let scroll = confirm.scroll;
    let (lines, used, scrolled) = build_scrolled_lines(
        scroll,
        header,
        &explanation,
        &command_text,
        destructive,
        chat_password,
        audit_unavailable,
        audit_verdict.as_deref(),
        &audit_reason,
        audit_model.as_deref(),
        same_as_session,
        &session_name,
        safety,
        app.theme.fg_style(),
        app.theme.danger_fg(),
        app.theme.warning_fg(),
        app.theme.muted(),
        app.theme.success_fg(),
        app.theme.accent,
        inner_width,
        max_content_rows,
    );
    // Rows, not logical lines (#608): every line below is one terminal row.
    debug_assert_eq!(lines.len(), used);
    if let Some(p) = app.pending_confirm.as_mut() {
        // Clamped here, so a resize never leaves the body scrolled past its end.
        let (offset, max, page) = scrolled.unwrap_or((0, 0, 0));
        p.scroll = offset;
        p.scroll_max = max;
        p.scroll_page = page;
    }
    let content_height = max_content_rows.min(used).max(1) as u16;

    // Center within the area (height already ≤ area.height).
    let modal_x = area.x + (area.width.saturating_sub(modal_width)) / 2;
    let modal_y = area.y + (area.height.saturating_sub(modal_height)) / 2;
    let modal_area = Rect::new(modal_x, modal_y, modal_width, modal_height);

    // Absolute guard: never write past the frame buffer.
    let frame = f.area();
    if modal_area.x.saturating_add(modal_area.width) > frame.width
        || modal_area.y.saturating_add(modal_area.height) > frame.height
    {
        return;
    }

    f.render_widget(Clear, modal_area);

    let production_kube = kubernetes && kube_target.as_ref().is_some_and(|(_, _, prod)| *prod);
    let border_color = if destructive || production_kube || strict_pod {
        app.theme.danger
    } else {
        app.theme.warning
    };
    let modal_title = if kubernetes && kube_fleet {
        match radius.len() {
            0 => " Confirm Kubernetes fleet ".to_string(),
            n => format!(" Confirm Kubernetes on {n} {} ", radius_kind.noun(n)),
        }
    } else if kubernetes {
        match kube_target {
            Some((name, namespace, _)) => format!(
                " Confirm Kubernetes: {} / {} ",
                name,
                namespace.as_deref().unwrap_or("all namespaces")
            ),
            None => " Confirm Kubernetes request ".to_string(),
        }
    } else if pod_target.is_some() && radius.is_empty() {
        " Confirm command in pod ".to_string()
    } else {
        // A canary stage counts the hosts still included (#705).
        let n = stage.as_ref().map_or(radius.len(), |s| s.included());
        let what = if stage.is_some() { "canary stage" } else { "command" };
        match n {
            0 if stage.is_some() => " Canary stage: every host left out ".to_string(),
            0 => " Confirm command ".to_string(),
            1 => format!(" Confirm {what} on 1 host "),
            n => format!(" Confirm {what} on {n} hosts "),
        }
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            modal_title,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(border_color));

    let inner = block.inner(modal_area);
    f.render_widget(&block, modal_area);

    if inner.height < 2 || inner.width == 0 {
        return;
    }

    // Split inner area: content + buttons (buttons always get 1 row).
    let content_len = content_height.min(inner.height.saturating_sub(1));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(content_len), Constraint::Length(1)])
        .split(inner);

    // Already wrapped to `inner_width` by `build_modal_lines`; no re-wrap.
    let content = Paragraph::new(lines);
    f.render_widget(content, chunks[0]);
    render_buttons(f, app, chunks[1]);
}

/// The dialog's safety line (#551): `Safety: 88% (model)`, `Safety:
/// rating…`, `Safety: unavailable (model)`. 100% = completely safe.
pub(crate) fn safety_line_text(score: &crate::app::SafetyScore) -> String {
    use crate::app::SafetyScore;
    match score {
        SafetyScore::Pending => "Safety: rating…".to_string(),
        SafetyScore::Ready { model, .. } => format!("Safety: {} ({model})", score.label()),
        SafetyScore::Unavailable { model } => format!("Safety: unavailable ({model})"),
    }
}

/// Estimate rows used by the arbiter audit block.
fn audit_display_rows(
    unavailable: bool,
    verdict: Option<&str>,
    reason: &str,
    model: Option<&str>,
) -> usize {
    if unavailable {
        return 1;
    }
    let Some(verdict) = verdict else {
        return 0;
    };
    if verdict.eq_ignore_ascii_case("AGREE") {
        return 1;
    }
    let mut rows = 1; // verdict header
    if !reason.is_empty() {
        rows += 1;
    }
    if model.is_some() {
        rows += 1;
    }
    rows
}

/// The fleet radius as modal text (#435): the counter line, and the member
/// list when expanded. `None` outside a fleet.
fn radius_lines(
    radius: &[String],
    kind: crate::app::FleetRadiusKind,
    context: Option<&str>,
    expanded: bool,
) -> Option<(String, Option<String>)> {
    if radius.is_empty() {
        return None;
    }
    let key = if expanded { "l: hide" } else { "l: list" };
    let context = context
        .map(|context| format!(" ({context})"))
        .unwrap_or_default();
    let header = format!(
        "Runs on {} {}{context} — {key}",
        radius.len(),
        kind.noun(radius.len())
    );
    Some((header, expanded.then(|| radius.join(", "))))
}

/// The header and host list of a canary stage window (#705): how many of
/// the listed hosts stay included, and the list with the cursor (`›`) and
/// the hosts left out marked.
pub(crate) fn stage_lines(radius: &[String], stage: &crate::app::StagePick) -> (String, Option<String>) {
    let n = radius.len();
    let included = stage.included();
    let header = if n > 1 {
        format!(
            "Runs on {included} of {n} hosts — ↑↓ choose, Space: leave out / bring back"
        )
    } else {
        format!("Runs on {n} host")
    };
    // The list starts at the cursor (#773 review): the header is cut at its
    // end when rows run out, so the host Space acts on is always the part
    // that stays drawn. What lies before and after is counted, not hidden.
    let mark = |i: usize, host: &str| {
        let cursor = if n > 1 && i == stage.cursor { "› " } else { "" };
        if stage.excluded.get(i).copied().unwrap_or(false) {
            format!("{cursor}{host} (left out)")
        } else {
            format!("{cursor}{host}")
        }
    };
    let start = stage.cursor.min(n.saturating_sub(1));
    let end = (start + STAGE_LIST_WINDOW).min(n);
    let mut parts: Vec<String> = (start..end).map(|i| mark(i, &radius[i])).collect();
    let mut around = Vec::new();
    if start > 0 {
        around.push(format!("{start} above"));
    }
    if end < n {
        around.push(format!("{} below", n - end));
    }
    if !around.is_empty() {
        parts.push(format!("… {}", around.join(", ")));
    }
    (header, Some(parts.join(", ")))
}

/// Hosts a stage window lists at once, from the cursor on (#705).
const STAGE_LIST_WINDOW: usize = 8;

/// Rows the header above the command may wrap to: the fleet radius line or
/// a pod tab's target line (`context … · namespace … · pod … · container …`),
/// which must not lose the pod and container to an ellipsis (#565 review).
///
/// Ten rows hold the longest pod line Kubernetes allows at the narrowest
/// dialog, word-wrapped: a context such as an EKS ARN, a namespace and a
/// container (DNS labels, ≤ 63 characters) and a pod name (DNS subdomain,
/// ≤ 253) — so the pod and container, at the end, are not the part cut
/// away. On a short terminal the header gets fewer rows still: the command
/// line always keeps its place (see `build_modal_lines`).
const HEADER_MAX_ROWS: usize = 10;

/// The header above the command, word-wrapped to `width` and cut to
/// [`HEADER_MAX_ROWS`] rows (the last one ends with `…` when cut).
fn header_rows(text: &str, width: usize) -> Vec<String> {
    header_rows_within(text, width, HEADER_MAX_ROWS)
}

/// [`header_rows`] cut to at most `max` rows (at least one).
fn header_rows_within(text: &str, width: usize, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut rows = crate::ui::help::wrap_words(text, width);
    if rows.len() > max {
        rows.truncate(max);
        if let Some(last) = rows.last_mut() {
            *last = truncate_to_rows(&format!("{last} …"), width, 1);
        }
    }
    rows
}

/// The least body rows worth scrolling: a window of one row plus the
/// position line.
const MIN_SCROLL_ROWS: usize = 2;
/// Rows for the parts around the command when all of it scrolls: no cutting.
const SCROLL_ALL_ROWS: usize = 10_000;

/// [`build_modal_lines`], but a body that does not fit scrolls (#658)
/// instead of being cut: the explanation — for a cluster write, the dry-run
/// diff — becomes a window of rows starting at `scroll`, with a position
/// line under it. The header above, and below the audit, the safety
/// rating, the destructive warning and the command stay in place, so they
/// are on screen whatever the scroll. A command cut to fit is repeated in
/// full at the end of the body.
///
/// Returns the lines, the rows they take and, when scrolling, the clamped
/// offset, the largest offset and the window height (one page). With too
/// few rows for a window beside the fixed parts — a small pane of a split
/// (#730) — everything scrolls together, the command first: what is about to
/// be approved can always be read whole.
#[allow(clippy::too_many_arguments)]
fn build_scrolled_lines(
    scroll: usize,
    radius: Option<(String, Option<String>)>,
    explanation: &str,
    command_text: &str,
    destructive: bool,
    chat_password: bool,
    audit_unavailable: bool,
    audit_verdict: Option<&str>,
    audit_reason: &str,
    audit_model: Option<&str>,
    same_as_session: bool,
    session_name: &str,
    safety: Option<(String, Style)>,
    fg: Style,
    danger: Style,
    warning: Style,
    muted: Style,
    success: Style,
    accent: ratatui::style::Color,
    inner_width: usize,
    max_rows: usize,
) -> (Vec<Line<'static>>, usize, Option<(usize, usize, usize)>) {
    let cut = |radius, explanation: &str| {
        build_modal_lines(
            radius,
            explanation,
            command_text,
            destructive,
            chat_password,
            audit_unavailable,
            audit_verdict,
            audit_reason,
            audit_model,
            same_as_session,
            session_name,
            safety.clone(),
            fg,
            danger,
            warning,
            muted,
            success,
            accent,
            inner_width,
            max_rows,
        )
    };
    let whole = || {
        let (lines, used) = cut(radius.clone(), explanation);
        (lines, used, None)
    };
    if max_rows == 0 {
        return whole();
    }
    let mut head = Vec::new();
    let mut head_rows = 0;
    push_header(
        &mut head,
        &mut head_rows,
        radius.clone(),
        fg,
        warning,
        inner_width,
        max_rows,
    );
    let remaining = max_rows.saturating_sub(head_rows);
    // The fixed part below the body, by itself: on half the room at most,
    // so a long command leaves the body a window (it is then repeated whole
    // in the body).
    let tail_room = |rows: usize| {
        build_modal_lines(
            None,
            "",
            command_text,
            destructive,
            chat_password,
            audit_unavailable,
            audit_verdict,
            audit_reason,
            audit_model,
            same_as_session,
            session_name,
            safety.clone(),
            fg,
            danger,
            warning,
            muted,
            success,
            accent,
            inner_width,
            rows,
        )
    };
    let explanation_rows = if explanation.is_empty() {
        Vec::new()
    } else {
        wrapped_rows(explanation, inner_width)
    };
    // The fixed part with a one-row command: audit, rating, destructive
    // warning, separator. These are never given up for the body.
    let (_, fixed_used) = build_modal_lines(
        None,
        "",
        "$",
        destructive,
        chat_password,
        audit_unavailable,
        audit_verdict,
        audit_reason,
        audit_model,
        same_as_session,
        session_name,
        safety.clone(),
        fg,
        danger,
        warning,
        muted,
        success,
        accent,
        inner_width,
        remaining,
    );
    let command_rows = wrapped_rows(command_text, inner_width);
    let command_rows_all = command_rows.clone();
    // What the fixed part takes with the whole command.
    let natural_need = fixed_used.saturating_sub(1) + command_rows.len();
    if explanation_rows.len() + natural_need <= remaining {
        return whole();
    }
    // A long command gets half the room at most (one row and the
    // «truncated» note at least) and is repeated whole in the body.
    let (tail, tail_used) = if natural_need * 2 > remaining {
        tail_room((remaining / 2).max(fixed_used + 1).min(remaining))
    } else {
        tail_room(remaining)
    };
    // Cut or not, read off the rows drawn: the whole command is there only
    // if its every row is.
    let tail_texts: Vec<String> = tail.iter().map(line_text).collect();
    let command_cut = !tail_texts
        .windows(command_rows.len())
        .any(|window| window == command_rows.as_slice());
    let body_room = remaining.saturating_sub(tail_used);
    let mut body = explanation_rows;
    let mut body_styles = vec![fg; body.len()];
    if command_cut {
        if !body.is_empty() {
            body.push(String::new());
            body_styles.push(fg);
        }
        body.push("Full command:".to_string());
        body_styles.push(muted);
        body_styles.extend(std::iter::repeat_n(warning, command_rows.len()));
        body.extend(command_rows);
    }
    if body.len() <= body_room || max_rows < MIN_SCROLL_ROWS + 1 {
        // Fits as it is, or no room for any window: the cut layout decides.
        return whole();
    }
    // A host list is picked from with the same arrows: there the fixed layout
    // stays unless it would hide a part of the command.
    let picks_hosts = radius.as_ref().is_some_and(|(_, list)| list.is_some());
    if body_room < MIN_SCROLL_ROWS && picks_hosts {
        let fixed = whole();
        let texts: Vec<String> = fixed.0.iter().map(line_text).collect();
        if texts
            .windows(command_rows_all.len())
            .any(|window| window == command_rows_all.as_slice())
        {
            return fixed;
        }
    }
    if body_room < MIN_SCROLL_ROWS {
        let mut all: Vec<Line<'static>> = Vec::new();
        push_header(
            &mut all,
            &mut 0,
            radius.clone(),
            fg,
            warning,
            inner_width,
            usize::MAX,
        );
        let mut texts: Vec<(&str, Style)> = Vec::new();
        if destructive {
            texts.push(("WARNING: This command may be destructive!", danger));
        }
        if chat_password {
            texts.push((CHAT_PASSWORD_WARNING, danger));
        }
        texts.push((command_text, warning));
        for (text, style) in texts {
            all.extend(
                wrapped_rows(text, inner_width)
                    .into_iter()
                    .map(|row| Line::from(Span::styled(row, style))),
            );
        }
        // The rest: explanation, audit, rating.
        let (rest, _) = build_modal_lines(
            None,
            explanation,
            "",
            false,
            false,
            audit_unavailable,
            audit_verdict,
            audit_reason,
            audit_model,
            same_as_session,
            session_name,
            safety.clone(),
            fg,
            danger,
            warning,
            muted,
            success,
            accent,
            inner_width,
            SCROLL_ALL_ROWS,
        );
        all.extend(rest);
        let window = max_rows - 1;
        let max = all.len().saturating_sub(window);
        let offset = scroll.min(max);
        let position = position_line(offset, window.min(all.len()), all.len(), inner_width, accent);
        let mut lines: Vec<Line<'static>> = all.into_iter().skip(offset).take(window).collect();
        lines.push(position);
        let used = lines.len();
        return (lines, used, Some((offset, max, window)));
    }
    let window = body_room - 1;
    let max = body.len() - window;
    let offset = scroll.min(max);
    let mut lines = head;
    lines.extend(
        body.iter()
            .zip(&body_styles)
            .skip(offset)
            .take(window)
            .map(|(row, style)| Line::from(Span::styled(row.clone(), *style))),
    );
    lines.push(position_line(offset, window, body.len(), inner_width, accent));
    lines.extend(tail);
    let used = lines.len();
    (lines, used, Some((offset, max, window)))
}

/// `rows 1–3 of 9 · ↓ 6 more · keys` under a scrolling window.
fn position_line(
    offset: usize,
    window: usize,
    total: usize,
    inner_width: usize,
    accent: ratatui::style::Color,
) -> Line<'static> {
    let last = offset + window;
    let mut position = format!("rows {}–{last} of {total}", offset + 1);
    if last < total {
        position.push_str(&format!(" · ↓ {} more", total - last));
    }
    position.push_str(" · ↑↓ PgUp PgDn Home End");
    Line::from(Span::styled(
        truncate_to_rows(&position, inner_width, 1),
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    ))
}

/// The text of a drawn row.
fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// Build modal body lines, truncating so wrapped height ≤ `max_rows`.
///
/// Returns the lines and the rows they take: one line per row (#608).
///
/// The fleet radius comes first and its counter line is never truncated
/// away: approving without seeing how many hosts it covers is exactly what
/// the gate exists to prevent.
fn build_modal_lines(
    radius: Option<(String, Option<String>)>,
    explanation: &str,
    command_text: &str,
    destructive: bool,
    chat_password: bool,
    audit_unavailable: bool,
    audit_verdict: Option<&str>,
    audit_reason: &str,
    audit_model: Option<&str>,
    same_as_session: bool,
    session_name: &str,
    safety: Option<(String, Style)>,
    fg: Style,
    danger: Style,
    warning: Style,
    muted: Style,
    success: Style,
    accent: ratatui::style::Color,
    inner_width: usize,
    max_rows: usize,
) -> (Vec<Line<'static>>, usize) {
    if max_rows == 0 {
        return (Vec::new(), 0);
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut used = 0usize;

    let push = |lines: &mut Vec<Line<'static>>, used: &mut usize, text: String, style: Style| {
        push_line(lines, used, max_rows, inner_width, text, style)
    };

    push_header(
        &mut lines,
        &mut used,
        radius,
        fg,
        warning,
        inner_width,
        max_rows,
    );

    // Everything between the header and the command leaves the command at
    // least one row: approving a command that is not on screen is what the
    // gate exists to prevent (#608 review).
    let before_command = max_rows.saturating_sub(1);
    let push_before_command =
        |lines: &mut Vec<Line<'static>>, used: &mut usize, text: String, style: Style| {
            push_line(lines, used, before_command, inner_width, text, style)
        };

    if !explanation.is_empty() && used < before_command {
        // Also leave the separator row below the command when there is one.
        let budget = before_command.saturating_sub(used).saturating_sub(1);
        let shown = budget > 0
            && push_before_command(
                &mut lines,
                &mut used,
                truncate_to_rows(explanation, inner_width, budget),
                fg,
            );
        if !shown {
            let _ = push_before_command(
                &mut lines,
                &mut used,
                "… (explanation truncated)".to_string(),
                muted,
            );
        }
    }

    if used < before_command {
        append_audit_lines(
            &mut lines,
            &mut used,
            before_command,
            inner_width,
            audit_unavailable,
            audit_verdict,
            audit_reason,
            audit_model,
            same_as_session,
            session_name,
            muted,
            success,
            danger,
            accent,
        );
    }

    if let Some((text, style)) = safety {
        if used < before_command {
            let _ = push_before_command(&mut lines, &mut used, text, style);
        }
    }

    if chat_password && used < before_command {
        let _ = push_before_command(
            &mut lines,
            &mut used,
            CHAT_PASSWORD_WARNING.to_string(),
            danger,
        );
    }

    if destructive && used < before_command {
        let _ = push_before_command(
            &mut lines,
            &mut used,
            "WARNING: This command may be destructive!".to_string(),
            danger,
        );
    }

    if used < max_rows {
        let cmd_budget = max_rows.saturating_sub(used).saturating_sub(1).max(1);
        let truncated = truncate_to_rows(command_text, inner_width, cmd_budget);
        let was_cut = truncated != command_text
            || estimate_wrapped_rows(command_text, inner_width) > cmd_budget;
        let _ = push(&mut lines, &mut used, truncated, warning);
        if was_cut && used < max_rows {
            let _ = push(
                &mut lines,
                &mut used,
                "… (command truncated)".to_string(),
                muted,
            );
        }
    }

    // Trailing blank separator when there is room.
    if used < max_rows {
        lines.push(Line::from(""));
        used += 1;
    }

    (lines, used)
}

/// The header above the command — the fleet radius or the pod target —
/// as [`build_modal_lines`] draws it.
fn push_header(
    lines: &mut Vec<Line<'static>>,
    used: &mut usize,
    radius: Option<(String, Option<String>)>,
    fg: Style,
    warning: Style,
    inner_width: usize,
    max_rows: usize,
) {
    let Some((header, list)) = radius else {
        return;
    };
    // Wrapped here, by words, so the rows counted for the modal height
    // are exactly the rows drawn.
    // Leave room for the command line and the separator below it, so a
    // short terminal never trades the command for the header.
    let room = max_rows.saturating_sub(2).min(HEADER_MAX_ROWS);
    for row in header_rows_within(&header, inner_width, room) {
        let _ = push_line(
            lines,
            used,
            max_rows,
            inner_width,
            row,
            warning.add_modifier(Modifier::BOLD),
        );
    }
    if let Some(list) = list {
        // Leave room for the command line and the separator.
        let budget = max_rows.saturating_sub(*used).saturating_sub(2).max(1);
        let shown = truncate_to_rows(&list, inner_width, budget);
        let _ = push_line(lines, used, max_rows, inner_width, shown, fg);
    }
}

fn append_audit_lines(
    lines: &mut Vec<Line<'static>>,
    used: &mut usize,
    max_rows: usize,
    inner_width: usize,
    unavailable: bool,
    verdict: Option<&str>,
    reason: &str,
    model: Option<&str>,
    same_as_session: bool,
    session_name: &str,
    muted: Style,
    success: Style,
    danger: Style,
    accent: ratatui::style::Color,
) {
    if *used >= max_rows {
        return;
    }
    if unavailable {
        let _ = push_line(
            lines,
            used,
            max_rows,
            inner_width,
            "Audit: check unavailable — decide from the explanation.".to_string(),
            muted,
        );
        return;
    }
    let Some(verdict) = verdict else {
        return;
    };
    if verdict.eq_ignore_ascii_case("AGREE") {
        let model_note = match model {
            Some(m) if same_as_session => {
                format!(" (same as session profile: {m})")
            }
            Some(m) if !session_name.is_empty() => {
                format!(" (arbiter profile: {m}; session: {session_name})")
            }
            Some(m) => format!(" (arbiter profile: {m})"),
            None => String::new(),
        };
        let _ = push_line(
            lines,
            used,
            max_rows,
            inner_width,
            format!("Audit: agree{model_note}"),
            success,
        );
        return;
    }
    let header = format!("Audit: {verdict}");
    let _ = push_line(
        lines,
        used,
        max_rows,
        inner_width,
        header,
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    );
    if !reason.is_empty() && *used < max_rows {
        let _ = push_line(
            lines,
            used,
            max_rows,
            inner_width,
            reason.to_string(),
            danger,
        );
    }
    if let Some(m) = model {
        if *used < max_rows {
            let label = if same_as_session {
                format!("— same as session profile: {m}")
            } else if !session_name.is_empty() {
                format!("— arbiter profile: {m} (session: {session_name})")
            } else {
                format!("— arbiter profile: {m}")
            };
            let _ = push_line(lines, used, max_rows, inner_width, label, muted);
        }
    }
}

/// Push `text` as one [`Line`] per wrapped row, if all of them fit in
/// `max_rows`; otherwise push nothing and return `false`.
fn push_line(
    lines: &mut Vec<Line<'static>>,
    used: &mut usize,
    max_rows: usize,
    inner_width: usize,
    text: String,
    style: Style,
) -> bool {
    if *used >= max_rows {
        return false;
    }
    let rows = wrapped_rows(&text, inner_width);
    if *used + rows.len() > max_rows {
        return false;
    }
    *used += rows.len();
    lines.extend(
        rows.into_iter()
            .map(|row| Line::from(Span::styled(row, style))),
    );
    true
}

/// `text` split on `\n` and hard-wrapped to `width` display columns: the
/// rows exactly as the dialog draws them (#608). Never empty.
pub(super) fn wrapped_rows(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let rows: Vec<String> = text
        .split('\n')
        .flat_map(|line| {
            if line.is_empty() {
                vec![String::new()]
            } else {
                crate::ui::text::wrap_text(line, width)
            }
        })
        .collect();
    if rows.is_empty() {
        vec![String::new()]
    } else {
        rows
    }
}

/// Truncate `text` so its wrapped row count is ≤ `max_rows`.
///
/// When any content is dropped, the result always includes a trailing `…`
/// (possibly replacing the last character of the last kept line) so truncation
/// is never silent.
fn truncate_to_rows(text: &str, width: usize, max_rows: usize) -> String {
    if max_rows == 0 || width == 0 {
        return String::new();
    }
    if estimate_wrapped_rows(text, width) <= max_rows {
        return text.to_string();
    }

    let mut kept: Vec<String> = Vec::new();
    let mut rows = 0usize;
    let all: Vec<&str> = text.split('\n').collect();
    let mut dropped = false;

    for line in &all {
        let line_rows = estimate_wrapped_rows(line, width);
        if rows + line_rows <= max_rows {
            kept.push((*line).to_string());
            rows += line_rows;
            continue;
        }

        // Current line does not fit as a whole — take a prefix into `remain` rows.
        dropped = true;
        let remain = max_rows.saturating_sub(rows);
        if remain == 0 {
            break;
        }
        let mut pieces = wrapped_rows(line, width);
        pieces.truncate(remain);
        if let Some(last) = pieces.last_mut() {
            *last = with_ellipsis(last, width);
        }
        kept.extend(pieces);
        return kept.join("\n");
    }

    // Dropped remaining lines (remain==0 break) — force a visible ellipsis.
    // Never call this when every source line was kept (that path cannot happen
    // after the early full-fit return, but guard anyway).
    if dropped || kept.len() < all.len() {
        ensure_ellipsis(&mut kept, width, max_rows);
    }
    if kept.is_empty() {
        "…".to_string()
    } else {
        kept.join("\n")
    }
}

/// `row` ending in `…` within `width` columns: appended when it fits,
/// otherwise in place of the last characters.
fn with_ellipsis(row: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let mut chars: Vec<char> = row.chars().collect();
    loop {
        let candidate: String = chars.iter().collect::<String>() + "…";
        if chars.is_empty() || candidate.width() <= width {
            return candidate;
        }
        chars.pop();
    }
}

/// Ensure `kept` ends with `…` and still wraps to ≤ `max_rows`.
fn ensure_ellipsis(kept: &mut Vec<String>, width: usize, max_rows: usize) {
    if kept.is_empty() {
        kept.push("…".to_string());
        return;
    }
    if kept.last().is_some_and(|l| l.ends_with('…')) {
        return;
    }
    let last = kept.last().cloned().unwrap_or_default();
    let candidate = format!("{last}…");
    let mut trial = kept.clone();
    if let Some(slot) = trial.last_mut() {
        *slot = candidate.clone();
    }
    if estimate_wrapped_rows(&trial.join("\n"), width) <= max_rows {
        *kept.last_mut().unwrap() = candidate;
        return;
    }
    // Replace last character of last line.
    let mut chars: Vec<char> = last.chars().collect();
    if chars.is_empty() {
        *kept.last_mut().unwrap() = "…".to_string();
    } else {
        *chars.last_mut().unwrap() = '…';
        *kept.last_mut().unwrap() = chars.into_iter().collect();
    }
}

/// Render the Approve and Deny buttons, storing their areas for hit-testing.
fn render_buttons(f: &mut Frame, app: &mut App, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let approve_label = "[ Approve (a) ]";
    let deny_label = "[ Deny (d) ]";
    let spacing = "   ";

    let approve_len = approve_label.chars().count() as u16;
    let deny_len = deny_label.chars().count() as u16;
    let spacing_len = spacing.chars().count() as u16;
    let total_len = approve_len + spacing_len + deny_len;

    let start_x = area.x + (area.width.saturating_sub(total_len)) / 2;

    let approve_area = Rect::new(start_x, area.y, approve_len.min(area.width), 1);
    let deny_x = start_x
        .saturating_add(approve_len)
        .saturating_add(spacing_len);
    let deny_area = Rect::new(
        deny_x,
        area.y,
        deny_len.min(area.width.saturating_sub(deny_x.saturating_sub(area.x))),
        1,
    );

    // Only store hit zones that sit inside the host area.
    if approve_area.width > 0 {
        app.confirm_button_areas.push((approve_area, true));
    }
    if deny_area.width > 0 && deny_area.x < area.x.saturating_add(area.width) {
        app.confirm_button_areas.push((deny_area, false));
    }

    let approve_selected = app.confirm_selected;
    let approve_hovered = app.hovered_button == Some(true);
    let approve_style = if approve_selected {
        Style::default()
            .fg(app.theme.surface)
            .bg(app.theme.success)
            .add_modifier(Modifier::BOLD)
    } else if approve_hovered {
        Style::default()
            .fg(app.theme.success)
            .bg(app.theme.surface)
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default().fg(app.theme.success).bg(app.theme.surface)
    };

    let deny_selected = !app.confirm_selected;
    let deny_hovered = app.hovered_button == Some(false);
    let deny_style = if deny_selected {
        Style::default()
            .fg(app.theme.surface)
            .bg(app.theme.danger)
            .add_modifier(Modifier::BOLD)
    } else if deny_hovered {
        Style::default()
            .fg(app.theme.danger)
            .bg(app.theme.surface)
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default().fg(app.theme.danger).bg(app.theme.surface)
    };

    f.render_widget(
        Paragraph::new(approve_label).style(approve_style),
        approve_area,
    );
    let spacing_area = Rect::new(
        start_x.saturating_add(approve_len),
        area.y,
        spacing_len.min(area.width.saturating_sub(approve_len)),
        1,
    );
    if spacing_area.width > 0 {
        f.render_widget(
            Paragraph::new(spacing).style(app.theme.muted()),
            spacing_area,
        );
    }
    if deny_area.width > 0 {
        f.render_widget(Paragraph::new(deny_label).style(deny_style), deny_area);
    }
}

/// How many terminal rows `text` takes in the dialog at `width` columns:
/// the length of [`wrapped_rows`], so estimate and drawing agree (#608).
fn estimate_wrapped_rows(text: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    wrapped_rows(text, width).len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, AppMode, PendingConfirm};
    use filar_core::CommandConfirmMode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use tokio::sync::oneshot;

    fn render_confirm(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                // Simulate chat area inset like the real layout (status + help).
                let chat = Rect::new(0, 2, width, height.saturating_sub(4).max(MIN_MODAL_HEIGHT));
                app.chat_area = chat;
                render_confirm_modal(f, app, chat);
            })
            .expect("confirm render must not panic");
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn fleet_pending(hosts: usize, expanded: bool) -> PendingConfirm {
        let mut p = pending("uname -r", false);
        p.radius = (1..=hosts).map(|i| format!("web-{i:02}")).collect();
        p.radius_expanded = expanded;
        p
    }

    #[test]
    fn the_fleet_gate_shows_the_host_count_before_approval() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(fleet_pending(12, false));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(screen.contains("Confirm command on 12 hosts"), "{screen}");
        assert!(screen.contains("Runs on 12 hosts — l: list"), "{screen}");
        assert!(
            !screen.contains("web-01"),
            "collapsed: a count, not a list\n{screen}"
        );
        assert!(screen.contains("$ uname -r"), "{screen}");
    }

    #[test]
    fn the_expanded_radius_names_the_hosts() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(fleet_pending(12, true));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(screen.contains("Runs on 12 hosts — l: hide"), "{screen}");
        assert!(
            screen.contains("web-01") && screen.contains("web-12"),
            "{screen}"
        );
        assert!(
            screen.contains("$ uname -r"),
            "the command stays visible\n{screen}"
        );
        assert!(
            !app.confirm_button_areas.is_empty(),
            "buttons stay on screen"
        );
    }

    #[test]
    fn kubernetes_radius_uses_pod_context_and_concrete_member_names() {
        let pods = vec![
            "prod-eu/shop/web-a/main".to_string(),
            "prod-us/shop/web-c/main".to_string(),
        ];
        assert_eq!(
            radius_lines(
                &pods,
                crate::app::FleetRadiusKind::Pods,
                Some("prod-eu, prod-us / shop"),
                false,
            ),
            Some((
                "Runs on 2 pods (prod-eu, prod-us / shop) — l: list".into(),
                None,
            ))
        );
        assert_eq!(
            radius_lines(
                &pods,
                crate::app::FleetRadiusKind::Pods,
                Some("prod-eu, prod-us / shop"),
                true,
            ),
            Some((
                "Runs on 2 pods (prod-eu, prod-us / shop) — l: hide".into(),
                Some("prod-eu/shop/web-a/main, prod-us/shop/web-c/main".into()),
            ))
        );
    }

    #[test]
    fn cluster_scope_radius_uses_the_cluster_noun() {
        let clusters = vec!["prod-eu/shop".to_string(), "prod-us/shop".to_string()];
        assert_eq!(
            radius_lines(
                &clusters,
                crate::app::FleetRadiusKind::Clusters,
                None,
                false,
            ),
            Some(("Runs on 2 clusters — l: list".into(), None))
        );
    }

    #[test]
    fn the_host_count_survives_a_cramped_modal() {
        // A long explanation and a hundred hosts on a small terminal: the
        // explanation and the list give way, the count does not.
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let mut p = fleet_pending(100, true);
        p.explanation = "why ".repeat(200);
        app.pending_confirm = Some(p);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 60, 12);
        assert!(screen.contains("Runs on 100 hosts"), "{screen}");
        assert!(
            !app.confirm_button_areas.is_empty(),
            "buttons stay on screen"
        );
    }

    fn rated(app: &mut App, score: crate::app::SafetyScore) {
        let mut p = pending("rm -rf /tmp/x", false);
        p.proposal_id = Some(7);
        app.pending_confirm = Some(p);
        app.safety_scores.insert(7, score);
        app.mode = AppMode::Confirming;
    }

    #[test]
    fn the_dialog_shows_the_safety_rating() {
        use crate::app::SafetyScore;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        rated(&mut app, SafetyScore::Pending);
        assert!(render_confirm(&mut app, 80, 24).contains("Safety: rating…"));

        rated(
            &mut app,
            SafetyScore::Ready {
                pct: 88,
                confidence: Some(0.9),
                model: "jev".into(),
            },
        );
        let screen = render_confirm(&mut app, 80, 24);
        assert!(screen.contains("Safety: 88% (jev)"), "{screen}");
        assert!(screen.contains("$ rm -rf /tmp/x"), "{screen}");
        assert!(
            !app.confirm_button_areas.is_empty(),
            "buttons stay on screen"
        );

        rated(
            &mut app,
            SafetyScore::Ready {
                pct: 62,
                confidence: Some(0.3),
                model: "jev".into(),
            },
        );
        assert!(render_confirm(&mut app, 80, 24).contains("Safety: ~62% (jev)"));

        rated(
            &mut app,
            SafetyScore::Unavailable {
                model: "jev".into(),
            },
        );
        assert!(render_confirm(&mut app, 80, 24).contains("Safety: unavailable (jev)"));
    }

    #[test]
    fn no_scorer_no_safety_line() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let mut p = pending("ls", false);
        p.proposal_id = Some(9);
        app.pending_confirm = Some(p);
        app.mode = AppMode::Confirming;
        assert!(!render_confirm(&mut app, 80, 24).contains("Safety"));
    }

    #[test]
    fn the_rating_colour_follows_the_thresholds() {
        use crate::app::{SafetyLevel, SafetyScore};
        let r = |pct| SafetyScore::Ready {
            pct,
            confidence: None,
            model: String::new(),
        };
        let t = (70, 40);
        assert_eq!(r(100).level(t), SafetyLevel::Safe);
        assert_eq!(r(70).level(t), SafetyLevel::Safe);
        assert_eq!(r(69).level(t), SafetyLevel::Warn);
        assert_eq!(r(40).level(t), SafetyLevel::Warn);
        assert_eq!(r(39).level(t), SafetyLevel::Danger);
        assert_eq!(r(0).level(t), SafetyLevel::Danger);
        assert_eq!(SafetyScore::Pending.level(t), SafetyLevel::Muted);
        assert_eq!(
            SafetyScore::Unavailable {
                model: String::new()
            }
            .level(t),
            SafetyLevel::Muted
        );
        // Configured thresholds move the bands.
        assert_eq!(r(60).level((50, 20)), SafetyLevel::Safe);
    }

    #[test]
    fn a_single_host_gate_has_no_radius_line() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending("uname -r", false));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(!screen.contains("Runs on"), "{screen}");
        assert!(screen.contains(" Confirm command "), "{screen}");
    }

    fn pending(command: &str, destructive: bool) -> PendingConfirm {
        let (tx, _rx) = oneshot::channel();
        PendingConfirm::new(command.to_string(), "long command".into(), destructive, tx)
    }

    #[test]
    fn a_heredoc_command_is_shown_line_by_line_without_control_chars() {
        // #799: the dialog keeps the heredoc's lines, expands tabs, and no
        // cell carries a control character; the pending command is untouched.
        let command = "tee /etc/x.conf << EOF\r\nbase {\n\tlog = on;\n}\nEOF";
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending(command, false));
        app.mode = AppMode::Confirming;
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal
            .draw(|f| {
                let chat = Rect::new(0, 2, 80, 26);
                app.chat_area = chat;
                render_confirm_modal(f, &mut app, chat);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut rows = Vec::new();
        for y in 0..30 {
            let mut row = String::new();
            for x in 0..80 {
                let sym = buf[(x, y)].symbol();
                assert!(!sym.chars().any(|c| c.is_control()), "control char {sym:?} at ({x},{y})");
                row.push_str(sym);
            }
            rows.push(row);
        }
        assert!(rows.iter().any(|r| r.contains("$ tee /etc/x.conf << EOF")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("        log = on;")), "{rows:#?}");
        assert_eq!(app.pending_confirm.as_ref().map(|p| p.command.as_str()), Some(command));
    }

    #[test]
    fn kubernetes_confirmation_shows_the_tool_arguments_and_target() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.kube = Some(crate::app::KubeTabState {
            target: filar_core::KubeCluster {
                name: "prod-eu".into(),
                tags: vec!["prod".into()],
                ..Default::default()
            },
            namespace: Some("shop".into()),
            connection_id: 1,
            pod: None,
        });
        let mut confirm = pending("k8s_get pods -l app=web", false);
        confirm.explanation = "Tool: k8s_get\nArguments: {\"selector\":\"app=web\"}".into();
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;

        let screen = render_confirm(&mut app, 100, 30);
        assert!(
            screen.contains("Confirm Kubernetes: prod-eu / shop"),
            "{screen}"
        );
        assert!(screen.contains("Tool: k8s_get"), "{screen}");
        assert!(screen.contains("Arguments:"), "{screen}");
        assert!(screen.contains("k8s_get pods -l app=web"), "{screen}");
    }

    /// Colour of the dialog's rounded top-left corner.
    fn confirm_border_color(app: &mut App) -> Option<ratatui::style::Color> {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let chat = Rect::new(0, 2, 100, 26);
                app.chat_area = chat;
                render_confirm_modal(f, app, chat);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .find(|&(x, y)| buf[(x, y)].symbol() == "╭")
            .map(|(x, y)| buf[(x, y)].fg)
    }

    fn pod_app(tags: Vec<String>) -> App {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.kube = Some(crate::app::KubeTabState {
            target: filar_core::KubeCluster {
                name: "prod-eu".into(),
                context: "prod-eu".into(),
                tags,
                ..Default::default()
            },
            namespace: Some("shop".into()),
            connection_id: 1,
            pod: Some(crate::app::KubePodTabState {
                pod_ref: filar_core::PodRef::by_selector("prod-eu", "shop", "app=web", None),
                pod: Some("web-7f9c".into()),
                container: Some("main".into()),
                limits: None,
                debug_target: None,
            }),
        });
        app.pending_confirm = Some(pending("cd /tmp && pwd", false));
        app.mode = AppMode::Confirming;
        app
    }

    #[test]
    fn pod_confirmation_shows_the_target_above_the_command() {
        let mut app = pod_app(vec![]);
        let screen = render_confirm(&mut app, 100, 30);
        assert!(screen.contains("Confirm command in pod"), "{screen}");
        // The separator follows the active glyph set (ASCII on Windows conhost).
        let dot = app.theme.glyphs().middle_dot;
        assert!(
            screen.contains(&format!(
                "context prod-eu {dot} namespace shop {dot} pod web-7f9c {dot} container main"
            )),
            "{screen}"
        );
        let target_row = screen.lines().position(|l| l.contains("pod web-7f9c")).unwrap();
        let command_row = screen.lines().position(|l| l.contains("$ cd /tmp && pwd")).unwrap();
        assert!(target_row < command_row, "{screen}");
        assert_eq!(confirm_border_color(&mut app), Some(app.theme.warning));
    }

    #[test]
    fn a_long_pod_target_wraps_instead_of_losing_the_container() {
        let mut app = pod_app(vec![]);
        app.kube.as_mut().unwrap().target.context =
            "arn:aws:eks:eu-central-1:123456789012:cluster/prod-eu".into();
        let screen = render_confirm(&mut app, 100, 30);
        assert!(screen.contains("container main"), "{screen}");
        assert!(screen.contains("$ cd /tmp && pwd"), "{screen}");
    }

    #[test]
    fn the_longest_pod_target_keeps_its_pod_and_container() {
        let mut app = pod_app(vec![]);
        {
            let kube = app.kube.as_mut().unwrap();
            kube.target.context =
                "arn:aws:eks:eu-central-1:123456789012:cluster/payments-production-eu-central".into();
            kube.namespace = Some("n".repeat(63));
            let pod = kube.pod.as_mut().unwrap();
            // The longest pod name Kubernetes accepts: 253 characters.
            pod.pod = Some(format!("{}-7f9c4d5b8-x2k9p", "p".repeat(236)));
            pod.container = Some("c".repeat(63));
        }
        let line = crate::app::pod_tab::pod_confirm_target_line(
            app.kube.as_ref().unwrap(),
            app.theme.glyphs(),
        )
        .unwrap();
        let rows = header_rows(&line, 68);
        assert!(rows.len() <= HEADER_MAX_ROWS, "{rows:?}");
        let shown = rows.join(" ");
        assert!(shown.contains(&"c".repeat(63)), "container kept: {rows:?}");
        assert!(!shown.contains('…'), "nothing cut: {rows:?}");
    }

    #[test]
    fn on_a_short_terminal_the_command_outranks_a_long_pod_header() {
        let mut app = pod_app(vec![]);
        app.kube.as_mut().unwrap().target.context =
            "arn:aws:eks:eu-central-1:123456789012:cluster/payments-production-eu-central".into();
        let screen = render_confirm(&mut app, 80, 12);
        assert!(screen.contains("$ cd /tmp && pwd"), "{screen}");
        assert!(screen.contains("Approve"), "{screen}");
    }

    #[test]
    fn a_wrapped_fleet_header_with_its_list_still_shows_the_command() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let mut confirm = fleet_pending(4, true);
        confirm.radius_context =
            Some("arn:aws:eks:eu-central-1:123456789012:cluster/prod-eu / shop".into());
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 100, 30);
        assert!(screen.contains("$ uname -r"), "{screen}");
        assert!(screen.contains("web-04"), "{screen}");
    }

    #[test]
    fn a_k8s_named_shell_command_in_a_pod_tab_keeps_the_pod_dialog() {
        let mut app = pod_app(vec![]);
        app.pending_confirm = Some(pending("k8s_cleanup.sh --all", false));
        let screen = render_confirm(&mut app, 100, 30);
        assert!(screen.contains("Confirm command in pod"), "{screen}");
        assert!(screen.contains("$ k8s_cleanup.sh --all"), "{screen}");
        assert!(!screen.contains("Confirm Kubernetes"), "{screen}");
    }

    #[test]
    fn prod_pod_or_a_tag_policy_colours_the_dialog_like_a_destructive_command() {
        let mut prod = pod_app(vec!["prod".into()]);
        assert_eq!(confirm_border_color(&mut prod), Some(prod.theme.danger));

        let mut policed = pod_app(vec!["pci".into()]);
        policed.tag_policies = vec![filar_core::TagPolicy {
            tag: "pci".into(),
            confirm_mode: CommandConfirmMode::Always,
        }];
        assert_eq!(confirm_border_color(&mut policed), Some(policed.theme.danger));
    }

    #[test]
    fn shell_command_with_kubernetes_prefix_keeps_the_shell_dialog() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending("k8s_cleanup.sh --all", false));
        app.mode = AppMode::Confirming;

        let screen = render_confirm(&mut app, 100, 30);
        assert!(screen.contains("Confirm command"), "{screen}");
        assert!(screen.contains("$ k8s_cleanup.sh --all"), "{screen}");
        assert!(!screen.contains("Confirm Kubernetes"), "{screen}");
    }

    #[test]
    fn huge_command_does_not_panic_on_small_terminal() {
        let mut app = App::new("local".into(), CommandConfirmMode::Allowlist);
        let huge = format!(
            "cat > /tmp/Modelfile.dev <<'EOF'\n{}\nEOF\necho done",
            "PARAMETER x 1\n".repeat(80)
        );
        app.pending_confirm = Some(pending(&huge, false));
        app.mode = AppMode::Confirming;
        render_confirm(&mut app, 120, 30);
        assert!(
            !app.confirm_button_areas.is_empty(),
            "buttons must remain hittable after truncate"
        );
        for (rect, _) in &app.confirm_button_areas {
            assert!(
                rect.y < 30,
                "button y={} must stay inside 120x30 frame",
                rect.y
            );
        }
    }

    #[test]
    fn destructive_huge_command_clamped() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let huge = "rm -rf /\n".repeat(100);
        app.pending_confirm = Some(pending(&huge, true));
        app.mode = AppMode::Confirming;
        render_confirm(&mut app, 80, 24);
        assert!(!app.confirm_button_areas.is_empty());
    }

    #[test]
    fn tiny_area_skips_modal_without_panic() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending("echo hi", false));
        app.mode = AppMode::Confirming;
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                render_confirm_modal(f, &mut app, Rect::new(0, 0, 20, 2));
            })
            .unwrap();
        assert!(app.confirm_button_areas.is_empty());
    }

    #[test]
    fn truncate_to_rows_shortens_long_text() {
        let text = "abcdefghijklmnopqrstuvwxyz".repeat(10);
        let out = truncate_to_rows(&text, 10, 3);
        assert!(estimate_wrapped_rows(&out, 10) <= 3);
        assert!(out.contains('…'));
    }

    #[test]
    fn truncate_marks_when_budget_exact() {
        // Three short lines, budget 2 → keep first two with ellipsis on last kept.
        let out = truncate_to_rows("aa\nbb\ncc\ndd", 10, 2);
        assert!(estimate_wrapped_rows(&out, 10) <= 2, "got {out:?}");
        assert!(out.contains('…'), "silent truncate forbidden: {out:?}");
    }

    #[test]
    fn truncate_does_not_ellipsis_when_text_fits() {
        let out = truncate_to_rows("hello\nworld", 20, 5);
        assert_eq!(out, "hello\nworld");
        assert!(!out.contains('…'));
    }

    #[test]
    fn truncate_leading_empty_lines_respects_budget() {
        let text = format!("{}{}", "\n\n", "ABCDEFGHIJKLMNOPQRSTUVWXYZ".repeat(5));
        let out = truncate_to_rows(&text, 8, 3);
        assert!(
            estimate_wrapped_rows(&out, 8) <= 3,
            "overflow rows: {out:?}"
        );
        assert!(out.contains('…') || out == "…");
    }

    /// The screen with each row's trailing padding removed.
    fn screen_rows(screen: &str) -> Vec<String> {
        screen.lines().map(|l| l.trim_end().to_string()).collect()
    }

    /// The dialog rows between its side borders, joined without line breaks:
    /// what the user can read of a hard-wrapped command.
    fn dialog_text(screen: &str) -> String {
        screen
            .lines()
            .filter_map(|row| {
                let start = row.find('│')?;
                let end = row.rfind('│')?;
                (end > start).then(|| row[start + '│'.len_utf8()..end].trim_end().to_string())
            })
            .collect::<String>()
    }

    #[test]
    fn a_stage_window_shows_how_many_hosts_stay_and_who_is_left_out() {
        // #705: a canary stage lists its hosts; the title counts the ones
        // still included.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut p = pending("systemctl restart nginx", false);
        p.radius = vec!["web-1".into(), "web-3".into(), "web-4".into()];
        p.radius_expanded = true;
        let mut stage = crate::app::StagePick::new(3);
        stage.excluded[1] = true;
        stage.cursor = 1;
        p.stage = Some(stage);
        app.pending_confirm = Some(p);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 100, 30);
        assert!(screen.contains("Confirm canary stage on 2 hosts"), "{screen}");
        let text = dialog_text(&screen);
        assert!(text.contains("Runs on 2 of 3 hosts"), "{text}");
        assert!(text.contains("› web-3 (left out)"), "{text}");
    }

    #[test]
    fn a_long_stage_list_follows_the_cursor() {
        // #773 review: with 200 hosts, the host under the cursor is shown.
        let hosts: Vec<String> = (1..=200).map(|i| format!("web-{i:03}")).collect();
        let mut stage = crate::app::StagePick::new(200);
        stage.cursor = 150;
        let (_, list) = stage_lines(&hosts, &stage);
        let list = list.unwrap();
        assert!(list.starts_with("› web-151"), "the cursor comes first: {list}");
        assert!(list.ends_with("… 150 above, 42 below"), "{list}");
        assert!(!list.contains("web-001"), "{list}");

        // Rendered in a small dialog, the selected host, the command and
        // the buttons are all on screen.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut p = pending("systemctl restart nginx", false);
        p.radius = hosts;
        p.radius_expanded = true;
        p.stage = Some(stage);
        app.pending_confirm = Some(p);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 60, 12);
        assert!(screen.contains("› web-151"), "{screen}");
        assert!(screen.contains("$ systemctl restart nginx"), "{screen}");
        assert!(screen.contains("[ Approve (a) ]"), "{screen}");
    }

    #[test]
    fn a_long_stage_command_scrolls_when_the_host_list_leaves_no_room() {
        let command = format!("systemctl restart {}", "nginx-extra.service ".repeat(8));
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut p = pending(command.trim(), false);
        p.radius = (1..=200).map(|i| format!("web-{i:03}")).collect();
        p.radius_expanded = true;
        p.stage = Some(crate::app::StagePick::new(200));
        app.pending_confirm = Some(p);
        app.mode = AppMode::Confirming;
        let mut seen = String::new();
        for _ in 0..12 {
            let screen = render_confirm(&mut app, 60, 12);
            assert!(!screen.contains("truncated"), "{screen}");
            seen.push_str(&screen);
            app.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::PageDown,
                crossterm::event::KeyModifiers::NONE,
            ));
        }
        for row in wrapped_rows(&format!("$ {}", command.trim()), 50) {
            assert!(seen.contains(row.trim_end()), "{row} was never on screen");
        }
    }

    #[test]
    fn a_long_command_is_drawn_whole_not_cut_after_its_first_row() {
        // #608: a query_logs call wider than three dialog rows.
        let query = format!(
            "query_logs vlogs-local --start 2026-11-01T00:00:00Z --end 2026-11-01T06:00:00Z --query '{}'",
            (1..=12)
                .map(|i| format!("service:api-{i:02} AND level:error"))
                .collect::<Vec<_>>()
                .join(" OR ")
        );
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending(&query, false));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 100, 40);
        let text = dialog_text(&screen);
        assert!(
            text.contains(&query) || text.contains("… (command truncated)"),
            "the whole command, or a visible notice\n{screen}"
        );
        // Plenty of room here: the command must not be cut at all.
        assert!(text.contains(&query), "{screen}");
        assert!(text.contains("service:api-12 AND level:error'"), "{screen}");
        assert!(screen.contains("[ Approve (a) ]"), "{screen}");
    }

    #[test]
    fn a_long_command_on_a_short_terminal_says_it_was_cut() {
        let query = format!("query_logs vlogs-local --query '{}'", "x".repeat(2000));
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending(&query, false));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 100, 14);
        assert!(screen.contains("… (command truncated)"), "{screen}");
        assert!(screen.contains("[ Approve (a) ]"), "{screen}");
    }

    #[test]
    fn an_explanation_with_blank_lines_is_drawn_on_separate_rows() {
        // #608: "{explanation}\n\nLog source: …" used to render glued.
        let mut confirm = pending("query_logs vlogs-local", false);
        confirm.explanation =
            "Errors from the api service over the last hour\n\nLog source: vlogs-local (VictoriaLogs)"
                .into();
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 100, 30);
        let rows = screen_rows(&screen);
        let first = rows
            .iter()
            .position(|r| r.contains("Errors from the api service over the last hour"))
            .unwrap_or_else(|| panic!("explanation missing\n{screen}"));
        assert!(
            !rows[first].contains("Log source"),
            "lines glued together\n{screen}"
        );
        assert!(
            rows[first + 1]
                .trim_matches(|c: char| c == '│' || c.is_whitespace())
                .is_empty(),
            "the blank line is kept\n{screen}"
        );
        assert!(
            rows[first + 2].contains("Log source: vlogs-local (VictoriaLogs)"),
            "{screen}"
        );
    }

    #[test]
    fn wrapped_rows_never_exceed_the_width() {
        for (text, width) in [
            ("", 10),
            ("a\n\nb", 10),
            ("abcdefghij", 10),
            ("abcdefghijk", 10),
            ("日本語のテキスト", 5),
        ] {
            for row in wrapped_rows(text, width) {
                use unicode_width::UnicodeWidthStr;
                assert!(row.width() <= width, "{row:?} wider than {width}");
            }
        }
        assert_eq!(wrapped_rows("a\n\nb", 10), vec!["a", "", "b"]);
        assert_eq!(wrapped_rows("日本語のテキスト", 5).len(), 4);
    }

    #[test]
    fn with_one_content_row_the_command_outranks_the_explanation() {
        // #608 review: a four-row dialog has one content row; the explanation
        // must not take it and leave Approve under no command at all.
        let mut confirm = pending("systemctl restart nginx", true);
        confirm.explanation = "Restart the web server to apply the new config".into();
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        for height in [8, 9, 10] {
            let screen = render_confirm(&mut app, 100, height);
            assert!(screen.contains("[ Approve (a) ]"), "{screen}");
            assert!(
                screen.contains("$ systemctl restart nginx"),
                "height {height}: the command keeps its row\n{screen}"
            );
        }
    }

    #[test]
    fn the_estimated_rows_are_the_rows_drawn() {
        // The modal is sized from `estimate_wrapped_rows`; the rows actually
        // drawn between its top border and the buttons must match it (#608
        // review), wide characters and blank lines included.
        let explanation = "Why:\n\nто, что проверяем — 日本語のテキスト".to_string();
        let command = format!("echo {}", "ab日本".repeat(40));
        let mut confirm = pending(&command, false);
        confirm.explanation = explanation.clone();
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 100, 40);
        let rows = screen_rows(&screen);
        let top = rows
            .iter()
            .position(|r| r.contains("╭"))
            .unwrap_or_else(|| panic!("no dialog\n{screen}"));
        let buttons = rows
            .iter()
            .position(|r| r.contains("[ Approve (a) ]"))
            .unwrap_or_else(|| panic!("no buttons\n{screen}"));
        let drawn = buttons - top - 1;
        // Between the dialog's rounded corners, read off the drawn border.
        let inner_width = rows[top].trim().chars().count().saturating_sub(2);
        let expected = estimate_wrapped_rows(&explanation, inner_width)
            + estimate_wrapped_rows(&format!("$ {command}"), inner_width)
            + 1; // separator above the buttons
        assert_eq!(drawn, expected, "{screen}");
        // A wide character's second cell reads as a space in `TestBackend`.
        let no_spaces = |t: &str| t.replace(' ', "");
        assert!(
            no_spaces(&dialog_text(&screen)).contains(&no_spaces(&command)),
            "the whole command is drawn\n{screen}"
        );
    }

    // ── scrolling the dialog (#658) ──────────────────────────────────────

    fn key(app: &mut App, code: crossterm::event::KeyCode) {
        app.handle_key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    /// A cluster write whose dry-run diff is far longer than the screen.
    fn long_diff() -> (PendingConfirm, oneshot::Receiver<bool>) {
        let (tx, rx) = oneshot::channel();
        let diff: Vec<String> = (1..=60)
            .map(|i| format!("+  \"key-{i:02}\": {i}"))
            .collect();
        let explanation = format!(
            "apply config\n\nTool: k8s_apply\n\nDry run:\napply 1 object(s):\n{}\nLAST DIFF LINE",
            diff.join("\n")
        );
        (
            PendingConfirm::new(
                "k8s_apply -n shop: ConfigMap/web".into(),
                explanation,
                true,
                tx,
            ),
            rx,
        )
    }

    #[test]
    fn a_long_diff_scrolls_to_its_end_with_the_buttons_in_place() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let (confirm, _rx) = long_diff();
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(screen.contains("rows 1–"), "position line\n{screen}");
        assert!(screen.contains("more · ↑↓ PgUp PgDn"), "{screen}");
        assert!(!screen.contains("LAST DIFF LINE"), "{screen}");
        assert!(
            !screen.contains("explanation truncated"),
            "scrolls, not cut\n{screen}"
        );
        assert!(
            screen.contains("WARNING: This command may be destructive!"),
            "{screen}"
        );
        assert!(
            screen.contains("$ k8s_apply -n shop: ConfigMap/web"),
            "{screen}"
        );
        assert!(screen.contains("[ Approve (a) ]"), "{screen}");

        key(&mut app, crossterm::event::KeyCode::End);
        let end = render_confirm(&mut app, 80, 24);
        assert!(end.contains("LAST DIFF LINE"), "{end}");
        assert!(!end.contains("more ·"), "nothing left below\n{end}");
        assert!(
            end.contains("[ Approve (a) ]") && end.contains("$ k8s_apply"),
            "{end}"
        );

        // PgUp moves a page back; Home returns to the top.
        let max = app.pending_confirm.as_ref().unwrap().scroll_max;
        key(&mut app, crossterm::event::KeyCode::PageUp);
        let page = app.pending_confirm.as_ref().unwrap().scroll_page;
        assert_eq!(app.pending_confirm.as_ref().unwrap().scroll, max - page);
        key(&mut app, crossterm::event::KeyCode::Down);
        assert_eq!(app.pending_confirm.as_ref().unwrap().scroll, max - page + 1);
        key(&mut app, crossterm::event::KeyCode::Home);
        let top = render_confirm(&mut app, 80, 24);
        assert!(
            top.contains("apply config") && top.contains("rows 1–"),
            "{top}"
        );
        assert_eq!(app.scroll, 0, "the chat behind did not move");
    }

    #[test]
    fn a_short_dialog_has_no_position_line_and_pgup_moves_the_chat() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending("ls", false));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(!screen.contains("rows 1–"), "{screen}");
        assert!(!app.pending_confirm.as_ref().unwrap().scrolls());
        // The chat needs something to scroll over.
        for i in 0..80 {
            app.push_error(format!("line {i}"));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        key(&mut app, crossterm::event::KeyCode::PageUp);
        assert!(app.scroll > 0, "PgUp scrolled the chat");
        key(&mut app, crossterm::event::KeyCode::End);
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn a_smaller_terminal_keeps_the_scroll_in_range_and_the_fleet_radius() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let (mut confirm, _rx) = long_diff();
        confirm.radius = (1..=12).map(|i| format!("web-{i:02}")).collect();
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        render_confirm(&mut app, 100, 40);
        key(&mut app, crossterm::event::KeyCode::End);
        let tall_max = app.pending_confirm.as_ref().unwrap().scroll_max;
        let small = render_confirm(&mut app, 80, 20);
        let p = app.pending_confirm.as_ref().unwrap();
        assert!(
            p.scroll_max > tall_max,
            "a smaller window has more to scroll"
        );
        assert!(p.scroll <= p.scroll_max);
        assert!(small.contains("Runs on 12 hosts"), "{small}");
        assert!(small.contains("[ Approve (a) ]"), "{small}");
        // Back to a big screen: the offset shrinks to the new end.
        render_confirm(&mut app, 100, 40);
        let p = app.pending_confirm.as_ref().unwrap();
        assert_eq!(p.scroll, p.scroll_max);
    }

    #[test]
    fn approving_after_scrolling_approves_the_same_command() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let (confirm, mut rx) = long_diff();
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        render_confirm(&mut app, 80, 24);
        key(&mut app, crossterm::event::KeyCode::PageDown);
        key(&mut app, crossterm::event::KeyCode::PageDown);
        assert!(app.pending_confirm.as_ref().unwrap().scroll > 0);
        key(&mut app, crossterm::event::KeyCode::Char('a'));
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(app.pending_confirm.is_none());
    }

    #[test]
    fn a_cut_command_is_repeated_whole_in_the_scrolled_body() {
        let command = format!("query_logs vlogs --query '{}' END", "x".repeat(900));
        let (tx, _rx) = oneshot::channel();
        let explanation = (1..=40)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(PendingConfirm::new(command, explanation, false, tx));
        app.mode = AppMode::Confirming;
        let top = render_confirm(&mut app, 80, 24);
        assert!(top.contains("… (command truncated)"), "{top}");
        key(&mut app, crossterm::event::KeyCode::End);
        let end = render_confirm(&mut app, 80, 24);
        assert!(
            end.contains("Full command:") || end.contains("' END"),
            "{end}"
        );
        assert!(
            end.contains("' END"),
            "the end of the command is reachable\n{end}"
        );
    }

    #[test]
    fn an_open_side_panel_leaves_the_scroll_keys_to_a_long_dialog() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.side_panel.open = true;
        let (confirm, _rx) = long_diff();
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        render_confirm(&mut app, 80, 24);
        let selected = app.side_panel.selected;
        key(&mut app, crossterm::event::KeyCode::Down);
        key(&mut app, crossterm::event::KeyCode::PageDown);
        let p = app.pending_confirm.as_ref().unwrap();
        assert_eq!(p.scroll, 1 + p.scroll_page, "the dialog scrolled");
        assert_eq!(app.side_panel.selected, selected, "the panel did not move");
        assert!(app.side_panel.open);
    }

    /// #752: a command with a password the user typed in the chat gets a
    /// red line, and the value itself is masked in the dialog.
    #[test]
    fn a_chat_password_is_warned_about_and_masked() {
        let (tx, _rx) = oneshot::channel();
        let mut confirm = PendingConfirm::new(
            "sed -i 's/old/Abc(**^/' /opt/app.conf".into(),
            "replace the password".into(),
            false,
            tx,
        );
        confirm.chat_password = true;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.chat_passwords = vec![("$FILAR_CHAT_PASSWORD_1".into(), "Abc(**^".into())];
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(screen.contains(CHAT_PASSWORD_WARNING), "{screen}");
        assert!(!screen.contains("Abc(**^"), "{screen}");
        assert!(screen.contains("‹secret FILAR_CHAT_PASSWORD_1›"), "{screen}");
    }

    #[test]
    fn no_chat_password_line_without_a_chat_password() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(pending("ls /opt", false));
        app.mode = AppMode::Confirming;
        let screen = render_confirm(&mut app, 80, 24);
        assert!(!screen.contains(CHAT_PASSWORD_WARNING), "{screen}");
    }

    #[test]
    fn a_long_command_never_pushes_out_the_destructive_warning() {
        let command = format!("k8s_delete pod -l '{}'", "app=x,".repeat(300));
        let (tx, _rx) = oneshot::channel();
        let explanation = (1..=40)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut confirm = PendingConfirm::new(command, explanation, true, tx);
        confirm.audit_verdict = Some("MISMATCH".into());
        confirm.audit_reason = "deletes more than asked".into();
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(confirm);
        app.mode = AppMode::Confirming;
        for height in [16, 20, 24, 30] {
            let screen = render_confirm(&mut app, 80, height);
            if app.pending_confirm.as_ref().unwrap().scrolls() {
                assert!(
                    screen.contains("WARNING: This command may be destructive!")
                        && screen.contains("Audit: MISMATCH")
                        && screen.contains("[ Approve (a) ]"),
                    "height {height}\n{screen}"
                );
            }
        }
        assert!(
            app.pending_confirm.as_ref().unwrap().scrolls(),
            "the last size scrolls"
        );
    }

    #[test]
    fn without_an_explanation_a_cut_command_is_still_readable_whole() {
        let command = format!("query_logs vlogs --query '{}' END", "y".repeat(2500));
        let (tx, _rx) = oneshot::channel();
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_confirm = Some(PendingConfirm::new(command, String::new(), false, tx));
        app.mode = AppMode::Confirming;
        let top = render_confirm(&mut app, 80, 24);
        assert!(top.contains("Full command:"), "{top}");
        assert!(app.pending_confirm.as_ref().unwrap().scrolls());
        key(&mut app, crossterm::event::KeyCode::End);
        let end = render_confirm(&mut app, 80, 24);
        assert!(end.contains("' END"), "{end}");
    }
}
