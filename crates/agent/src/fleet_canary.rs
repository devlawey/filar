//! The result of the canary stage of a fleet write (#703).
//!
//! [`CanaryReport`] is what stage 1 of a [`FleetWritePlan`] produced on the
//! canary host: the command's output, the read-only snapshots taken before
//! and after it, their diff and the verdict. It travels two ways:
//!
//! - **to the person** — whole, in [`FleetView::canary`] and in the
//!   confirmation window of stage 2;
//! - **to the model** — only [`CanaryReport::headline`]: host, exit code,
//!   whether the snapshot matched, the verdict. Never the output or the
//!   snapshots, for the same containment reason as the fold (#430).
//!
//! A stop ([`CanaryVerdict::Stopped`]) means the remaining hosts receive
//! nothing. A cancel stops the stage but does not undo what already ran on
//! the canary host; [`CANCEL_NOTE`] says so.
//!
//! [`FleetWritePlan`]: crate::fleet_write::FleetWritePlan
//! [`FleetView::canary`]: crate::fleet_view::FleetView::canary

use std::time::Duration;

use filar_core::CanaryRequirement;

use crate::fleet_write::FleetWritePlan;

/// Told to the user whenever a canary write is cancelled.
pub const CANCEL_NOTE: &str =
    "Cancelling stops the stage; what already ran on the host is not rolled back.";

/// Longest output or snapshot kept in a report, in characters — bounds
/// memory for a host that printed megabytes; the panel shows a few lines.
pub const MAX_CANARY_TEXT: usize = 16 * 1024;

/// Why the canary stage stopped the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanaryStop {
    /// The command exited non-zero (`None` = no exit code was reported).
    NonZeroExit(Option<i32>),
    /// The snapshot after the command differs from the plan's expectation.
    SnapshotMismatch,
    /// A snapshot could not be taken (it failed or exited non-zero); with
    /// no snapshot there is nothing to compare, so the run stops.
    SnapshotFailed(String),
    /// The canary host did not answer within the per-host deadline.
    HostTimeout(Duration),
    /// The user cancelled the stage.
    Cancelled,
    /// The canary host could not be reached, or its executor failed.
    Failed(String),
}

impl CanaryStop {
    /// One line for the feed and the model.
    pub fn line(&self) -> String {
        match self {
            Self::NonZeroExit(Some(code)) => format!("the command exited with code {code}"),
            Self::NonZeroExit(None) => "the command reported no exit code".into(),
            Self::SnapshotMismatch => "the snapshot after the command differs from the expected one".into(),
            Self::SnapshotFailed(reason) => format!("the state snapshot failed: {reason}"),
            Self::HostTimeout(limit) => {
                format!("the host did not answer within {}s", limit.as_secs())
            }
            Self::Cancelled => format!("cancelled by the user. {CANCEL_NOTE}"),
            Self::Failed(reason) => format!("the host could not run the command: {reason}"),
        }
    }
}

/// The outcome of the canary stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanaryVerdict {
    /// Every requirement held; stage 2 may be offered.
    Passed,
    /// The run stops here; the remaining hosts get nothing.
    Stopped(CanaryStop),
}

/// What stage 1 produced on the canary host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryReport {
    /// The canary host.
    pub host: String,
    /// The command it ran (or would have run).
    pub command: String,
    /// The command's stdout, when it ran (bounded).
    pub stdout: String,
    /// The command's stderr, when it ran (bounded).
    pub stderr: String,
    /// The command's exit code, when it ran.
    pub exit_code: Option<i32>,
    /// The snapshot before the command, when the plan has one.
    pub before: Option<String>,
    /// The snapshot after the command, when it was taken.
    pub after: Option<String>,
    /// What the plan expects the snapshot after to be.
    pub expected_after: Option<String>,
    /// Line diff of `before` → `after`; `None` without both snapshots,
    /// empty when they are identical.
    pub diff: Option<String>,
    /// Whether the full (not bounded) snapshot after the command equals
    /// `expected_after`; `None` when there is nothing to compare.
    pub snapshot_matched: Option<bool>,
    /// Whether the run goes on.
    pub verdict: CanaryVerdict,
}

impl CanaryReport {
    /// An empty report for `plan`, before anything ran.
    pub(crate) fn start(plan: &FleetWritePlan) -> Self {
        Self {
            host: plan.canary_host().to_string(),
            command: plan.command().to_string(),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: None,
            before: None,
            after: None,
            expected_after: plan.snapshot().and_then(|s| s.expected_after.clone()),
            diff: None,
            snapshot_matched: None,
            verdict: CanaryVerdict::Passed,
        }
    }

    /// Stop the report with `stop`.
    pub(crate) fn stopped(mut self, stop: CanaryStop) -> Self {
        self.verdict = CanaryVerdict::Stopped(stop);
        self
    }

    /// Whether stage 2 may be offered.
    pub fn passed(&self) -> bool {
        self.verdict == CanaryVerdict::Passed
    }

    /// Judge a finished canary against the plan: the exit code first, then
    /// the snapshot when the group requires `snapshot-matches`. `full_after`
    /// is the snapshot as the host printed it — compared in full, since
    /// [`after`](Self::after) is bounded for display only.
    pub(crate) fn judge(mut self, plan: &FleetWritePlan, full_after: Option<&str>) -> Self {
        self.diff = match (&self.before, &self.after) {
            (Some(before), Some(after)) => Some(snapshot_diff(before, after)),
            _ => None,
        };
        self.snapshot_matched = match (full_after, &self.expected_after) {
            (Some(after), Some(expected)) => Some(after.trim() == expected.trim()),
            _ => None,
        };
        if self.exit_code != Some(0) {
            let code = self.exit_code;
            return self.stopped(CanaryStop::NonZeroExit(code));
        }
        if plan.requirements().contains(&CanaryRequirement::SnapshotMatches)
            && self.snapshot_matched != Some(true)
        {
            return self.stopped(CanaryStop::SnapshotMismatch);
        }
        self.verdict = CanaryVerdict::Passed;
        self
    }

    /// The line the model gets: no output, no snapshots — only facts it
    /// needs to explain the outcome.
    pub fn headline(&self) -> String {
        let exit = self
            .exit_code
            .map_or_else(|| "no exit code".to_string(), |c| format!("exit {c}"));
        let snapshot = match self.snapshot_matched {
            Some(true) => ", snapshot as expected",
            Some(false) => ", snapshot differs from the expected one",
            None => "",
        };
        match &self.verdict {
            CanaryVerdict::Passed => {
                format!("Canary {}: passed ({exit}{snapshot}).", self.host)
            }
            CanaryVerdict::Stopped(stop) => format!(
                "Canary {}: stopped — {} ({exit}{snapshot}). The command was not sent to any other host.",
                self.host,
                stop.line()
            ),
        }
    }

    /// The canary host's state in one cell, for tables and exports (#705):
    /// `canary, passed (exit 0)` or `canary, stopped: <reason>`.
    pub fn state_cell(&self) -> String {
        match &self.verdict {
            CanaryVerdict::Passed => format!(
                "canary, passed ({})",
                self.exit_code
                    .map_or_else(|| "no exit code".to_string(), |c| format!("exit {c}"))
            ),
            CanaryVerdict::Stopped(stop) => format!("canary, stopped: {}", stop.line()),
        }
    }

    /// The lines a person reads: the headline, the snapshots' diff and the
    /// command's output. Host text is shown as printed; the UI sanitises it.
    pub fn view_lines(&self) -> Vec<String> {
        let mut lines = vec![self.headline()];
        if let Some(diff) = &self.diff {
            if diff.is_empty() {
                lines.push("Snapshot unchanged.".into());
            } else {
                lines.push("Snapshot diff (before → after):".into());
                lines.extend(diff.lines().map(str::to_string));
            }
        }
        if let Some(expected) = &self.expected_after {
            lines.push(format!("Expected after: {}", expected.trim()));
        }
        let out = self.stdout.trim_end();
        if !out.is_empty() {
            lines.push("Output:".into());
            lines.extend(out.lines().map(str::to_string));
        }
        let err = self.stderr.trim_end();
        if !err.is_empty() {
            lines.push("Errors:".into());
            lines.extend(err.lines().map(str::to_string));
        }
        lines
    }
}

/// A minimal line diff of two snapshots, counting repeated lines: `- ` for
/// each occurrence `before` has beyond `after`, `+ ` for each occurrence
/// `after` has beyond `before`, in their own order. Empty when the two hold
/// the same lines the same number of times.
pub fn snapshot_diff(before: &str, after: &str) -> String {
    use std::collections::HashMap;

    fn surplus(from: &str, against: &str, mark: &str, out: &mut Vec<String>) {
        let mut available: HashMap<&str, usize> = HashMap::new();
        for line in against.lines() {
            *available.entry(line).or_default() += 1;
        }
        for line in from.lines() {
            match available.get_mut(line) {
                Some(n) if *n > 0 => *n -= 1,
                _ => out.push(format!("{mark} {line}")),
            }
        }
    }

    let mut out = Vec::new();
    surplus(before, after, "-", &mut out);
    surplus(after, before, "+", &mut out);
    out.join("\n")
}

/// `text` cut to [`MAX_CANARY_TEXT`] characters on a char boundary.
pub(crate) fn bounded(text: &str) -> String {
    match text.char_indices().nth(MAX_CANARY_TEXT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_lists_removed_then_added_lines() {
        assert_eq!(snapshot_diff("a\nb\n", "a\nb\n"), "");
        assert_eq!(snapshot_diff("a\nold\n", "a\nnew\n"), "- old\n+ new");
        // Repeated lines count (#771 review).
        assert_eq!(snapshot_diff("a\na\n", "a\n"), "- a");
        assert_eq!(snapshot_diff("a\n", "a\na\nb\n"), "+ a\n+ b");
    }

    #[test]
    fn the_headline_carries_no_host_output() {
        let report = CanaryReport {
            host: "web-2".into(),
            command: "systemctl restart nginx".into(),
            stdout: "SECRET-LOOKING OUTPUT".into(),
            stderr: "more".into(),
            exit_code: Some(3),
            before: Some("inactive".into()),
            after: Some("failed".into()),
            expected_after: Some("active".into()),
            diff: Some("- inactive\n+ failed".into()),
            snapshot_matched: Some(false),
            verdict: CanaryVerdict::Stopped(CanaryStop::NonZeroExit(Some(3))),
        };
        let line = report.headline();
        assert!(line.contains("web-2") && line.contains("exit 3"), "{line}");
        assert!(line.contains("not sent to any other host"), "{line}");
        for leak in ["SECRET-LOOKING", "inactive", "failed\n", "active\n"] {
            assert!(!line.contains(leak), "{line}");
        }
        let view = report.view_lines().join("\n");
        assert!(view.contains("SECRET-LOOKING OUTPUT") && view.contains("+ failed"), "{view}");
    }

    #[test]
    fn a_cancel_says_nothing_is_rolled_back() {
        assert!(CanaryStop::Cancelled.line().contains("not rolled back"));
    }

    #[test]
    fn bounded_cuts_long_text() {
        let long = "x".repeat(MAX_CANARY_TEXT + 10);
        assert_eq!(bounded(&long).chars().count(), MAX_CANARY_TEXT + 1);
        assert_eq!(bounded("short"), "short");
    }
}
