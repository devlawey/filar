//! Configuration comparison across a fleet of network devices (#718).
//!
//! A fleet of switches is mostly asked one question: *do their
//! configurations agree, and where not, how?* The raw answer to
//! `show running-config` never agrees byte for byte — every device stamps
//! it with the time of the last change, a byte count, its own generated
//! comments — so the ordinary fold ([`crate::fleet_fold`]) would report every
//! device as different. This module turns a configuration into something
//! comparable and compares it:
//!
//! 1. **Capture** — the vendor's read-only configuration command
//!    ([`config_command`]): `show running-config` (Cisco),
//!    `show configuration | display set` (Junos), `/export` (RouterOS). It
//!    is not sent by this module: the agent proposes it, the user approves
//!    it, and the fleet runs it on every member behind the read-only
//!    catalog like any other read ([`is_config_capture`] recognises it).
//! 2. **Normalisation** ([`normalize_config`]) — volatile lines are dropped
//!    (timestamps, byte counts, generated comments, the chassis banner of
//!    Junos, RouterOS's export header), RouterOS's wrapped lines are joined,
//!    trailing whitespace goes, and secret values are masked as `<secret>`
//!    (password hashes carry a per-device salt, and a configuration shown in
//!    the feed and saved with Ctrl+S must not carry them).
//! 3. **Diff and fold** ([`fold_configs`]) — devices with the same
//!    normalised configuration form a group; the largest group is the
//!    reference (ties go to the group met first in composition order), and
//!    every other device is diffed against it line by line. Devices without
//!    a configuration keep their own outcome — no contact, a refused login,
//!    a timeout, an error printed by the device, skipped, not applicable,
//!    cancelled — never a "difference".
//!
//! # What the model sees
//!
//! Counts, never configuration lines: who forms the reference, and per
//! device `+added / -removed` lines against it ([`ConfigFold`]'s
//! `Display`). A configuration is host output, and host output does not go
//! to the model (#430's containment argument). The lines themselves are
//! for the person: [`ConfigFold::diff_text`] goes to the feed (and so into
//! the Ctrl+S export) and the side panel.
//!
//! # Writes
//!
//! None. Comparing is a read; the fleet stays read-only for network devices
//! (a canary write needs an SSH canary host, #701).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use filar_core::error::Result;
use filar_core::fleet_op::{FleetOperation, FleetTarget, HostHandle};
use filar_core::NetVendor;
use filar_transport::{CommandExecutor, CommandResult};

use crate::fleet_fold::Failure;
use crate::fleet_result::{HostState, OperationResult};
use crate::fleet_run::{FleetRunReport, HostRun};
use crate::fleet_view::{GroupRole, ViewDropped, ViewGroup};

/// The vendor's read-only command that prints the whole configuration.
pub fn config_command(vendor: NetVendor) -> &'static str {
    match vendor {
        NetVendor::Ios | NetVendor::Iosxe | NetVendor::Nxos => "show running-config",
        // `display set` gives one statement per line, which diffs cleanly;
        // the hierarchical form would report a moved brace as a change.
        NetVendor::Junos => "show configuration | display set",
        NetVendor::Routeros => "/export",
    }
}

/// Whether `command` captures the whole configuration on `vendor` — the
/// commands whose answers [`fold_configs`] compares.
///
/// Matched on whitespace-separated words, case-sensitively as the device
/// would parse them, with the usual abbreviations: `show run`,
/// `show running`, `sh run`; `show configuration`, with or without
/// `| display set`; `/export` and `export`, alone or with `terse`,
/// `compact` or `verbose`. A command that shows a part of the
/// configuration (`show running-config interface Gi0/1`, `| include …`) is
/// not a capture — its answer is compared by the ordinary fold.
pub fn is_config_capture(vendor: NetVendor, command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    match vendor {
        NetVendor::Ios | NetVendor::Iosxe | NetVendor::Nxos => matches!(
            words.as_slice(),
            [show, run] if is_prefix(show, "show", 2)
                && matches!(*run, "run" | "runn" | "runni" | "runnin" | "running" | "running-config"
                    | "running-c" | "running-co" | "running-con" | "running-conf" | "running-confi")
        ),
        NetVendor::Junos => match words.as_slice() {
            [show, conf] => is_prefix(show, "show", 2) && is_prefix(conf, "configuration", 4),
            [show, conf, "|", display, set] => {
                is_prefix(show, "show", 2)
                    && is_prefix(conf, "configuration", 4)
                    && is_prefix(display, "display", 4)
                    && *set == "set"
            }
            _ => false,
        },
        NetVendor::Routeros => match words.as_slice() {
            [export] => matches!(*export, "/export" | "export"),
            [export, mode] => {
                matches!(*export, "/export" | "export")
                    && matches!(*mode, "terse" | "compact" | "verbose")
            }
            _ => false,
        },
    }
}

/// `word` is `full` or an abbreviation of it at least `min` characters long.
fn is_prefix(word: &str, full: &str, min: usize) -> bool {
    word.len() >= min && full.starts_with(word)
}

/// Placeholder written in place of a secret value.
pub const SECRET_MASK: &str = "<secret>";

/// Keywords whose next value (after an optional numeric encryption type)
/// is a secret, in Cisco and Junos syntax.
const SECRET_KEYWORDS: &[&str] = &[
    "secret",
    "password",
    "key",
    "key-string",
    "community",
    "encrypted-password",
    "authentication-key",
    "pre-shared-key",
    "md5",
];

/// A configuration made comparable: the lines that describe the device's
/// state, without what changes on its own and without secret values.
///
/// - Cisco (IOS, IOS-XE, NX-OS): `Building configuration...`,
///   `Current configuration : N bytes`, every comment line (`!`, which
///   carries `! Last configuration change at …`, NX-OS's `!Time: …`) and
///   `ntp clock-period` (rewritten by the device as the clock drifts).
/// - Junos: `## …` comments (`## Last commit: …`) and the chassis banner
///   (`{master:0}`, `{primary:node0}`).
/// - RouterOS: `#` comments (the export header with its date, software id
///   and serial number), and a line wrapped with a trailing `\` is joined
///   with its continuation.
/// - Everywhere: carriage returns and trailing whitespace go, blank lines
///   go, and secret values become [`SECRET_MASK`].
pub fn normalize_config(vendor: NetVendor, raw: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut pending = String::new();
    for line in raw.split('\n') {
        let line = line.trim_end_matches(['\r', ' ', '\t']);
        // RouterOS wraps a long statement: `... \` then an indented rest.
        if vendor == NetVendor::Routeros {
            if let Some(head) = line.strip_suffix('\\') {
                pending.push_str(if pending.is_empty() { head } else { head.trim_start() });
                continue;
            }
            if !pending.is_empty() {
                let joined = format!("{pending}{}", line.trim_start());
                pending.clear();
                push_kept(vendor, &joined, &mut lines);
                continue;
            }
        }
        push_kept(vendor, line, &mut lines);
    }
    if !pending.is_empty() {
        push_kept(vendor, &pending, &mut lines);
    }
    lines
}

fn push_kept(vendor: NetVendor, line: &str, out: &mut Vec<String>) {
    let line = line.trim_end();
    let trimmed = line.trim_start();
    if trimmed.is_empty() || is_volatile(vendor, trimmed) {
        return;
    }
    out.push(mask_secrets(line));
}

fn is_volatile(vendor: NetVendor, line: &str) -> bool {
    match vendor {
        NetVendor::Ios | NetVendor::Iosxe | NetVendor::Nxos => {
            line.starts_with('!')
                || line.starts_with("Building configuration")
                || line.starts_with("Current configuration :")
                || line.starts_with("ntp clock-period")
        }
        NetVendor::Junos => {
            line.starts_with("##") || (line.starts_with('{') && line.ends_with('}') && !line.contains(' '))
        }
        NetVendor::Routeros => line.starts_with('#'),
    }
}

/// `line` with the value after every secret keyword replaced by
/// [`SECRET_MASK`]: `enable secret 9 $9$…` → `enable secret 9 <secret>`,
/// `set system root-authentication encrypted-password "$6$…"` →
/// `… encrypted-password <secret>`, `snmp-server community public RO` →
/// `snmp-server community <secret> RO`. RouterOS `/export` prints no secret
/// values (only `show-sensitive` would, and the read-only catalog refuses
/// it), and its `key=value` form is masked the same way for the keys above.
fn mask_secrets(line: &str) -> String {
    let indent_len = line.len() - line.trim_start().len();
    let (indent, body) = line.split_at(indent_len);
    let words: Vec<&str> = body.split(' ').collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut mask_next = false;
    let mut quoted = false;
    for word in words {
        if quoted {
            // Still inside a masked quoted value.
            if word.ends_with('"') {
                quoted = false;
            }
            continue;
        }
        if mask_next {
            if word.chars().all(|c| c.is_ascii_digit()) && !word.is_empty() && word.len() <= 2 {
                // The encryption type (`secret 9 …`, `password 7 …`).
                out.push(word.to_string());
                continue;
            }
            mask_next = false;
            // `key chain NAME` names a key chain; it is not a key.
            if word == "chain" {
                out.push(word.to_string());
                continue;
            }
            if word.starts_with('"') && !(word.len() > 1 && word.ends_with('"')) {
                quoted = true;
            }
            out.push(SECRET_MASK.to_string());
            continue;
        }
        if let Some((key, _)) = word.split_once('=') {
            if SECRET_KEYWORDS.contains(&key) {
                out.push(format!("{key}={SECRET_MASK}"));
                continue;
            }
        }
        if SECRET_KEYWORDS.contains(&word.trim_end_matches(';')) && !word.ends_with(';') {
            mask_next = true;
        }
        out.push(word.to_string());
    }
    format!("{indent}{}", out.join(" "))
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

/// One line of a line diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    /// In both.
    Same(String),
    /// Only in the reference.
    Removed(String),
    /// Only in the compared configuration.
    Added(String),
}

/// Edit distance above which the exact diff gives way to a set difference:
/// two configurations that far apart are not one device drifting from the
/// other, and the exact diff would cost time and memory for nothing.
const MAX_EXACT_EDITS: usize = 4000;

/// A line diff turning `reference` into `other` (Myers, shortest edit
/// script). Past [`MAX_EXACT_EDITS`] edits it degrades to "the lines only
/// in one of them", in their own order.
pub fn diff_lines(reference: &[String], other: &[String]) -> Vec<DiffLine> {
    myers(reference, other).unwrap_or_else(|| set_difference(reference, other))
}

fn myers(a: &[String], b: &[String]) -> Option<Vec<DiffLine>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max = (a.len() + b.len()).min(MAX_EXACT_EDITS) as isize;
    let offset = max + 1;
    let width = (2 * max + 3) as usize;
    let mut v = vec![0isize; width];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = false;
    'outer: for d in 0..=max {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let idx = (k + offset) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found = true;
                break 'outer;
            }
            k += 2;
        }
    }
    if !found {
        return None;
    }
    // Walk back through the trace.
    let mut out = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..trace.len() as isize).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let idx = |k: isize| (k + offset) as usize;
        let prev_k = if k == -d || (k != d && v[idx(k - 1)] < v[idx(k + 1)]) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = if d == 0 { 0 } else { v[idx(prev_k)] };
        let prev_y = prev_x - prev_k;
        while x > prev_x.max(0) && y > prev_y.max(0) {
            x -= 1;
            y -= 1;
            out.push(DiffLine::Same(a[x as usize].clone()));
        }
        if d == 0 {
            break;
        }
        if x == prev_x {
            y -= 1;
            out.push(DiffLine::Added(b[y as usize].clone()));
        } else {
            x -= 1;
            out.push(DiffLine::Removed(a[x as usize].clone()));
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        out.push(DiffLine::Same(a[x as usize].clone()));
    }
    out.reverse();
    Some(out)
}

fn line_counts(lines: &[String]) -> BTreeMap<&str, usize> {
    let mut m: BTreeMap<&str, usize> = BTreeMap::new();
    for l in lines {
        *m.entry(l.as_str()).or_default() += 1;
    }
    m
}

fn set_difference(a: &[String], b: &[String]) -> Vec<DiffLine> {
    let count = line_counts;
    let mut in_b = count(b);
    let mut removed = Vec::new();
    for l in a {
        match in_b.get_mut(l.as_str()) {
            Some(c) if *c > 0 => *c -= 1,
            _ => removed.push(DiffLine::Removed(l.clone())),
        }
    }
    let mut in_a = count(a);
    let mut added = Vec::new();
    for l in b {
        match in_a.get_mut(l.as_str()) {
            Some(c) if *c > 0 => *c -= 1,
            _ => added.push(DiffLine::Added(l.clone())),
        }
    }
    removed.extend(added);
    removed
}

/// Lines added and removed in a diff.
pub fn diff_counts(diff: &[DiffLine]) -> (usize, usize) {
    diff.iter().fold((0, 0), |(a, r), line| match line {
        DiffLine::Added(_) => (a + 1, r),
        DiffLine::Removed(_) => (a, r + 1),
        DiffLine::Same(_) => (a, r),
    })
}

/// Unchanged lines shown around each change.
const CONTEXT_LINES: usize = 2;
/// Most diff lines shown per device; the rest is counted, not shown.
pub const MAX_DIFF_LINES_PER_DEVICE: usize = 300;

/// The diff as text: changed lines with [`CONTEXT_LINES`] of context,
/// `-` removed, `+` added, `  ` context, `…` between distant changes; at
/// most [`MAX_DIFF_LINES_PER_DEVICE`] lines.
pub fn render_diff(diff: &[DiffLine]) -> String {
    let changed: Vec<bool> = diff.iter().map(|l| !matches!(l, DiffLine::Same(_))).collect();
    let near = |i: usize| {
        let lo = i.saturating_sub(CONTEXT_LINES);
        let hi = (i + CONTEXT_LINES).min(diff.len().saturating_sub(1));
        (lo..=hi).any(|j| changed[j])
    };
    let mut out: Vec<String> = Vec::new();
    let mut gap = false;
    let mut shown = 0usize;
    let mut cut = 0usize;
    for (i, line) in diff.iter().enumerate() {
        if !near(i) {
            gap = true;
            continue;
        }
        if shown >= MAX_DIFF_LINES_PER_DEVICE {
            if changed[i] {
                cut += 1;
            }
            continue;
        }
        if gap && !out.is_empty() {
            out.push("  …".into());
        }
        gap = false;
        out.push(match line {
            DiffLine::Same(l) => format!("  {l}"),
            DiffLine::Removed(l) => format!("- {l}"),
            DiffLine::Added(l) => format!("+ {l}"),
        });
        shown += 1;
    }
    if cut > 0 {
        out.push(format!("  … {cut} more changed lines not shown"));
    }
    out.join("\n")
}

// ---------------------------------------------------------------------------
// Fold
// ---------------------------------------------------------------------------

/// How one device came out of a configuration comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigOutcome {
    /// In the reference group.
    Reference,
    /// Differs from the reference by this many lines.
    Differs {
        /// Lines only in this device's configuration.
        added: usize,
        /// Lines only in the reference.
        removed: usize,
    },
    /// No configuration to compare: the device's own fleet state (no
    /// contact, auth rejected, timeout, error, skipped, n/a, cancelled).
    NotCompared {
        /// Why.
        state: HostState,
        /// For an error: the first line the device printed, when it can be
        /// quoted (#513).
        reason: Option<String>,
    },
}

/// One device's row of the comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRow {
    /// The device's configured name.
    pub host: String,
    /// What came out.
    pub outcome: ConfigOutcome,
    /// For a differing device: the rendered diff against the reference.
    /// Person-facing only.
    pub diff: Option<String>,
    /// Lines in its normalised configuration, when it has one.
    pub lines: Option<usize>,
}

/// A configuration comparison across a fleet of network devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFold {
    command: String,
    /// The reference group, in composition order.
    reference: Vec<String>,
    /// Whether the reference group is a strict majority of the devices that
    /// have a configuration.
    majority: bool,
    /// Devices that have a configuration.
    compared: usize,
    rows: Vec<ConfigRow>,
}

impl ConfigFold {
    /// The command every device was asked.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Devices of the reference group.
    pub fn reference(&self) -> &[String] {
        &self.reference
    }

    /// Every device, in composition order.
    pub fn rows(&self) -> &[ConfigRow] {
        &self.rows
    }

    /// Devices that differ from the reference.
    pub fn differing(&self) -> impl Iterator<Item = &ConfigRow> {
        self.rows
            .iter()
            .filter(|r| matches!(r.outcome, ConfigOutcome::Differs { .. }))
    }

    /// The person-facing text: the reference, then each differing device
    /// with its diff, then the devices without a configuration. For the
    /// feed (and so the Ctrl+S export) and the side panel — never the model.
    pub fn diff_text(&self) -> String {
        let mut out = vec![format!("Configuration comparison ({}):", self.command)];
        if self.reference.is_empty() {
            out.push("no device returned a configuration.".into());
        } else {
            out.push(format!(
                "reference: {} ({})",
                self.reference.join(", "),
                if self.majority { "majority" } else { "largest group, no majority" }
            ));
        }
        let differing: Vec<&ConfigRow> = self.differing().collect();
        if !self.reference.is_empty() && differing.is_empty() {
            out.push("every compared device matches the reference.".into());
        }
        for row in differing {
            let ConfigOutcome::Differs { added, removed } = row.outcome else { continue };
            out.push(String::new());
            out.push(format!("{} — +{added} / -{removed} lines against the reference:", row.host));
            if let Some(diff) = &row.diff {
                out.push(diff.clone());
            }
        }
        let not_compared: Vec<String> = self
            .rows
            .iter()
            .filter_map(|r| match &r.outcome {
                ConfigOutcome::NotCompared { state, reason } => Some(match reason {
                    Some(reason) => format!("{}: {state} — {reason}", r.host),
                    None => format!("{}: {state}", r.host),
                }),
                _ => None,
            })
            .collect();
        if !not_compared.is_empty() {
            out.push(String::new());
            out.push("not compared:".into());
            out.extend(not_compared.into_iter().map(|l| format!("  {l}")));
        }
        out.push(String::new());
        out.push(format!(
            "Normalised before comparing: timestamps, byte counts and generated comments removed; \
             secret values shown as {SECRET_MASK} and not compared."
        ));
        out.join("\n")
    }

    /// The panel's groups: the reference (its size as the sample) and each
    /// differing device with its diff.
    pub fn view_groups(&self) -> Vec<ViewGroup> {
        let mut groups = Vec::new();
        if !self.reference.is_empty() {
            let lines = self
                .rows
                .iter()
                .find(|r| r.outcome == ConfigOutcome::Reference)
                .and_then(|r| r.lines)
                .unwrap_or(0);
            groups.push(ViewGroup {
                hosts: self.reference.clone(),
                sample: format!("reference configuration: {lines} lines after normalisation"),
                role: if self.majority { GroupRole::Baseline } else { GroupRole::Split },
                exits: vec![None; self.reference.len()],
            });
        }
        for row in self.differing() {
            let ConfigOutcome::Differs { added, removed } = row.outcome else { continue };
            groups.push(ViewGroup {
                hosts: vec![row.host.clone()],
                sample: format!(
                    "+{added} / -{removed} lines\n{}",
                    row.diff.as_deref().unwrap_or_default()
                ),
                role: GroupRole::Differs,
                exits: vec![None],
            });
        }
        groups
    }

    /// The panel's devices without a configuration.
    pub fn view_dropped(&self) -> Vec<ViewDropped> {
        self.rows
            .iter()
            .filter_map(|r| match &r.outcome {
                ConfigOutcome::NotCompared { state, reason } => Some(ViewDropped {
                    host: r.host.clone(),
                    state: *state,
                    exit_code: None,
                    reason: reason.clone(),
                }),
                _ => None,
            })
            .collect()
    }
}

/// The model's copy: the reference and per-device counts, no configuration
/// line. A quoted error line is the same short, plain quote the ordinary
/// fold allows (#505, #513).
impl fmt::Display for ConfigFold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "configuration comparison: {} of {} devices returned a configuration \
             (normalised: timestamps, byte counts and generated comments removed, secrets masked)",
            self.compared,
            self.rows.len()
        )?;
        if self.reference.is_empty() {
            writeln!(f, "no reference: no device returned a configuration")?;
        } else {
            writeln!(
                f,
                "reference ({}): {}",
                if self.majority { "majority" } else { "largest group, no majority" },
                self.reference.join(", ")
            )?;
        }
        for row in &self.rows {
            match &row.outcome {
                ConfigOutcome::Reference => {}
                ConfigOutcome::Differs { added, removed } => writeln!(
                    f,
                    "  {}: differs from the reference: +{added} / -{removed} lines",
                    row.host
                )?,
                ConfigOutcome::NotCompared { state, reason } => match reason {
                    Some(reason) => writeln!(f, "  {}: {state} | {reason}", row.host)?,
                    None => writeln!(f, "  {}: {state}", row.host)?,
                },
            }
        }
        write!(
            f,
            "The differing lines are shown to the user in the feed and the side panel (Ctrl+J), \
             not here."
        )
    }
}

/// Fold the answers of a configuration capture: group the devices by
/// normalised configuration, diff each one outside the largest group
/// against it, and keep every other device's own outcome.
///
/// `result` is updated: a device that differs from the reference is marked
/// divergent, so the summary headline counts it as `differs`.
pub fn fold_configs(
    command: &str,
    op: &FleetOperation,
    report: &FleetRunReport,
    result: &mut OperationResult,
) -> Result<ConfigFold> {
    struct Captured {
        handle: HostHandle,
        host: String,
        lines: Vec<String>,
    }
    let mut captured: Vec<Captured> = Vec::new();
    let mut rows: Vec<(HostHandle, ConfigRow)> = Vec::new();
    for (handle, member) in op.handles().zip(op.members()) {
        let host = member.name();
        let state = result.state_for(handle).unwrap_or(HostState::Skipped);
        let run = report.run_for(handle);
        let vendor = match member.target() {
            FleetTarget::Net(m) => Some(m.target.vendor),
            _ => None,
        };
        match (state, run, vendor) {
            (HostState::Success, Some(HostRun::Answered(answer)), Some(vendor)) => {
                captured.push(Captured {
                    handle,
                    host: host.clone(),
                    lines: normalize_config(vendor, &answer.stdout),
                });
                rows.push((
                    handle,
                    ConfigRow { host, outcome: ConfigOutcome::Reference, diff: None, lines: None },
                ));
            }
            (state, run, _) => {
                let reason = match (state, run) {
                    (HostState::ExecutionError, Some(HostRun::Answered(answer))) => {
                        Failure::of(answer).reason
                    }
                    _ => None,
                };
                // A member that is not a network device answered a command
                // it should never have been asked; it has no configuration
                // to compare, so it shows as not applicable.
                let state = if vendor.is_none() && state.answered() {
                    HostState::NotApplicable
                } else {
                    state
                };
                rows.push((
                    handle,
                    ConfigRow {
                        host,
                        outcome: ConfigOutcome::NotCompared { state, reason },
                        diff: None,
                        lines: None,
                    },
                ));
            }
        }
    }

    // Groups of identical configurations, in order of first appearance.
    let mut groups: Vec<(Vec<String>, Vec<usize>)> = Vec::new();
    for (i, c) in captured.iter().enumerate() {
        match groups.iter_mut().find(|(lines, _)| *lines == c.lines) {
            Some((_, members)) => members.push(i),
            None => groups.push((c.lines.clone(), vec![i])),
        }
    }
    let reference = groups
        .iter()
        .enumerate()
        // The largest; among equals, the first met.
        .max_by(|(ia, (_, a)), (ib, (_, b))| a.len().cmp(&b.len()).then(ib.cmp(ia)))
        .map(|(i, _)| i);
    let majority = reference.is_some_and(|r| groups[r].1.len() * 2 > captured.len());
    let mut reference_hosts = Vec::new();
    if let Some(r) = reference {
        let (ref_lines, ref_members) = &groups[r];
        for (gi, (lines, members)) in groups.iter().enumerate() {
            let diff = (gi != r).then(|| diff_lines(ref_lines, lines));
            for &m in members {
                let c = &captured[m];
                let row = rows
                    .iter_mut()
                    .find(|(h, _)| *h == c.handle)
                    .map(|(_, row)| row)
                    .expect("every captured device has a row");
                row.lines = Some(c.lines.len());
                match &diff {
                    None => row.outcome = ConfigOutcome::Reference,
                    Some(diff) => {
                        let (added, removed) = diff_counts(diff);
                        row.outcome = ConfigOutcome::Differs { added, removed };
                        row.diff = Some(render_diff(diff));
                        result.mark_divergent(c.handle);
                    }
                }
            }
        }
        reference_hosts = ref_members.iter().map(|&m| captured[m].host.clone()).collect();
    }
    Ok(ConfigFold {
        command: command.to_string(),
        reference: reference_hosts,
        majority,
        compared: captured.len(),
        rows: rows.into_iter().map(|(_, row)| row).collect(),
    })
}

// ---------------------------------------------------------------------------
// Device answers in a fleet
// ---------------------------------------------------------------------------

/// A network device's executor as a fleet member (#718).
///
/// A device has no exit code (`PromptExecutor` reports `None`), and the
/// fleet reads `None` as a command that ended abnormally. This wrapper
/// gives the fleet what it expects: `0` for a clean answer, `1` when the
/// device printed an error line (which `PromptExecutor` puts on stderr).
/// Nothing else changes; the command and the output pass through as they
/// are.
pub struct DeviceAnswers(Arc<dyn CommandExecutor>);

impl DeviceAnswers {
    /// Wrap a device executor.
    pub fn new(inner: Arc<dyn CommandExecutor>) -> Self {
        Self(inner)
    }
}

#[async_trait::async_trait]
impl CommandExecutor for DeviceAnswers {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        let mut result = self.0.run(command).await?;
        if result.exit_code.is_none() {
            result.exit_code = Some(if result.stderr.trim().is_empty() { 0 } else { 1 });
        }
        Ok(result)
    }

    async fn cancel(&self) -> Result<()> {
        self.0.cancel().await
    }
}

#[cfg(test)]
mod tests;
