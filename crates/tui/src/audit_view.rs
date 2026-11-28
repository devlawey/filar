//! Read-only audit-journal viewer (#700): state, filters, line formatting
//! and export helpers.
//!
//! The viewer never writes to the journal — it only reads the files the
//! collector ([`crate::audit`]) appends to. Rendering lives in
//! `ui::audit_view`; the app opens it from the help overlay (F1, then A)
//! and feeds load/export results back through [`AuditViewMsg`].

use filar_core::audit::{AuditDecision, AuditRecord};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// How many recent records the viewer loads, newest first.
pub const VIEW_RECORD_LIMIT: usize = 500;

/// How many of the session's own records the Ctrl+S export appends as a
/// tail under the journal link.
pub const EXPORT_TAIL: usize = 20;

/// State of the audit-journal overlay while it is open.
///
/// `records` is newest-first (the order the viewer shows and scrolls);
/// exports reverse it back to chronological order.
#[derive(Debug)]
pub struct AuditViewer {
    /// Journal directory the records were loaded from.
    pub dir: PathBuf,
    /// Which opening of the viewer this is (#700 review): load/export
    /// results carry the generation they were started with, and a result
    /// from an earlier opening is discarded instead of updating this one.
    pub generation: u64,
    /// Loaded records, newest first.
    pub records: Vec<AuditRecord>,
    /// A load task is in flight.
    pub loading: bool,
    /// A load problem to surface (unreadable directory or file); records
    /// from the remaining files are still shown.
    pub load_error: Option<String>,
    /// Index of the first visible row within the filtered list.
    pub scroll: usize,
    /// Decision filter, cycled with `d`. `None` = all decisions.
    pub decision: Option<AuditDecision>,
    /// Target substring filter (case-insensitive over kind, name, host).
    pub target_query: String,
    /// The target filter line being edited, if any (`t` opens it).
    pub target_input: Option<String>,
    /// An export task is in flight.
    pub exporting: bool,
    /// Outcome of the last export, shown in the overlay.
    pub export_status: Option<String>,
}

impl AuditViewer {
    /// A viewer about to load `dir`'s recent records.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            generation: 0,
            records: Vec::new(),
            loading: true,
            load_error: None,
            scroll: 0,
            decision: None,
            target_query: String::new(),
            target_input: None,
            exporting: false,
            export_status: None,
        }
    }

    /// Whether a record passes the current decision and target filters.
    pub fn matches(&self, r: &AuditRecord) -> bool {
        if let Some(d) = self.decision {
            if r.decision != d {
                return false;
            }
        }
        if !self.target_query.is_empty() {
            let q = self.target_query.to_lowercase();
            let hit = r.target.kind.to_lowercase().contains(&q)
                || r.target.name.to_lowercase().contains(&q)
                || r
                    .target
                    .host
                    .as_deref()
                    .is_some_and(|h| h.to_lowercase().contains(&q));
            if !hit {
                return false;
            }
        }
        true
    }

    /// The records passing the filters, newest first.
    pub fn filtered(&self) -> Vec<&AuditRecord> {
        self.records.iter().filter(|r| self.matches(r)).collect()
    }

    /// Cycle the decision filter: all → approved → denied → cancelled → all.
    pub fn cycle_decision(&mut self) {
        self.decision = match self.decision {
            None => Some(AuditDecision::Approved),
            Some(AuditDecision::Approved) => Some(AuditDecision::Denied),
            Some(AuditDecision::Denied) => Some(AuditDecision::Cancelled),
            Some(_) => None,
        };
        self.scroll = 0;
    }

    /// Keep the scroll inside the filtered list (last row at the bottom).
    pub fn clamp_scroll(&mut self) {
        let max = self.filtered().len().saturating_sub(1);
        self.scroll = self.scroll.min(max);
    }
}

/// The lowercase decision label used in lines and filters.
pub fn decision_label(d: AuditDecision) -> &'static str {
    match d {
        AuditDecision::Approved => "approved",
        AuditDecision::Denied => "denied",
        AuditDecision::Auto => "auto",
        AuditDecision::Cancelled => "cancelled",
    }
}

/// One record as the issue's line: «время · цель · решение · rating ·
/// вердикт · команда». `sep` is the separator glyph (the theme's
/// `middle_dot`, ASCII `-` on consoles without it); missing optional
/// fields render as `-`. The command is never truncated here — the
/// renderer cuts to the terminal width, exports keep it whole.
pub fn format_record_line(r: &AuditRecord, sep: &str) -> String {
    // RFC 3339 second precision: "2026-01-02T03:04:05Z" → date + time.
    // Checked slices (#700 review): the journal is external input, and a
    // multi-byte `ts` must render as-is, never panic on a byte boundary.
    let time = match (r.ts.get(..10), r.ts.get(11..19)) {
        (Some(date), Some(clock)) => format!("{date} {clock}"),
        _ => r.ts.clone(),
    };
    let target = if r.target.name.is_empty() {
        r.target.kind.clone()
    } else {
        format!("{}:{}", r.target.kind, r.target.name)
    };
    let rating = r
        .risk_score
        .map(|s| s.to_string())
        .unwrap_or_else(|| "-".to_string());
    let verdict = r.arbiter_verdict.as_deref().unwrap_or("-");
    format!(
        "{time} {sep} {target} {sep} {} {sep} {rating} {sep} {verdict} {sep} {}",
        decision_label(r.decision),
        r.command
    )
}

/// Load up to `limit` recent records from the journal directory, newest
/// first, plus the first read problem encountered (if any).
///
/// Records are ordered by timestamp across all files before the cut
/// (#700 review): the writer may resume the base file after an indexed
/// rollover (a chain-mode switch), so file order alone is not chronology.
///
/// Synchronous file I/O — callers on the runtime offload this via
/// `spawn_blocking`. A file that cannot be read (a malformed line is an
/// error, #696) is skipped with its error surfaced; the remaining files
/// still load, so one bad file does not blank the whole view.
pub fn load_recent(dir: &Path, limit: usize) -> (Vec<AuditRecord>, Option<String>) {
    let files = match filar_core::audit::journal_files(dir) {
        Ok(files) => files,
        Err(e) => return (Vec::new(), Some(e.to_string())),
    };
    // Retain only the newest `limit` candidates while scanning (#700
    // review): a large retained journal must not exhaust memory just to
    // show 500 rows. A min-heap keyed by (ts, scan order) evicts the
    // oldest candidate; the scan-order tie-break keeps the stable-sort
    // behaviour for equal timestamps (later-scanned records win).
    let mut heap: BinaryHeap<Reverse<Newest>> = BinaryHeap::new();
    let mut error = None;
    let mut seq = 0u64;
    for path in &files {
        match scan_newest(path, limit, &mut seq) {
            Ok(file_heap) => {
                heap.extend(file_heap);
                while heap.len() > limit {
                    heap.pop();
                }
            }
            Err(e) => {
                if error.is_none() {
                    error = Some(e);
                }
            }
        }
    }
    // Ascending by `Reverse<Newest>` is newest-first by (ts, scan order).
    let out = heap
        .into_sorted_vec()
        .into_iter()
        .map(|Reverse(n)| n.record)
        .collect();
    (out, error)
}

/// A retained load candidate: timestamp order, scan order as tie-break.
struct Newest {
    ts: String,
    seq: u64,
    record: AuditRecord,
}

impl PartialEq for Newest {
    fn eq(&self, other: &Self) -> bool {
        self.ts == other.ts && self.seq == other.seq
    }
}

impl Eq for Newest {}

impl PartialOrd for Newest {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Newest {
    fn cmp(&self, other: &Self) -> Ordering {
        self.ts.cmp(&other.ts).then(self.seq.cmp(&other.seq))
    }
}

/// Scan one journal file line by line, keeping at most `limit` newest
/// records in a local min-heap. A malformed line discards the whole file
/// (same contract as `read_records`); the caller merges the local heap
/// only on success, so a bad file contributes nothing.
fn scan_newest(
    path: &Path,
    limit: usize,
    seq: &mut u64,
) -> Result<BinaryHeap<Reverse<Newest>>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut heap: BinaryHeap<Reverse<Newest>> = BinaryHeap::new();
    for (i, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|e| format!("{}: {e}", path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        let record: AuditRecord = serde_json::from_str(&line)
            .map_err(|e| format!("{} line {}: {e}", path.display(), i + 1))?;
        *seq += 1;
        if limit > 0 {
            heap.push(Reverse(Newest { ts: record.ts.clone(), seq: *seq, record }));
            if heap.len() > limit {
                heap.pop();
            }
        }
    }
    Ok(heap)
}

/// Write records (newest-first, as the viewer holds them) to a separate
/// `audit-export-<timestamp>.jsonl` under `base_dir`, in chronological
/// order. The journal itself is never touched.
///
/// Records were masked when the collector wrote them (#698), so the
/// export carries no secret values either. A name collision gets a
/// numeric suffix; the file is created exclusively, never overwritten.
pub fn export_records(base_dir: &Path, records: &[AuditRecord]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(base_dir)
        .map_err(|e| format!("cannot create export directory {}: {e}", base_dir.display()))?;
    let mut data = String::new();
    for r in records.iter().rev() {
        let line = serde_json::to_string(r).map_err(|e| format!("cannot serialize record: {e}"))?;
        data.push_str(&line);
        data.push('\n');
    }
    let stamp = filar_core::audit::now_rfc3339().replace(':', "-");
    for n in 0..1000u32 {
        let name = if n == 0 {
            format!("audit-export-{stamp}.jsonl")
        } else {
            format!("audit-export-{stamp}.{n}.jsonl")
        };
        let path = base_dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                file.write_all(data.as_bytes())
                    .map_err(|e| format!("cannot write export {}: {e}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create export {}: {e}", path.display())),
        }
    }
    Err("too many export files with the same timestamp".to_string())
}

/// The audit section appended to a Ctrl+S session export (#700): a link
/// to the journal directory and the tail of this session's records.
///
/// A record belongs to this session only when both its `session_id` and
/// its `run_id` match (#700 review): tab ids are process-local counters,
/// so an earlier run's first tab must not leak into this run's export.
/// Records without a `run_id` (written before the field existed) are never
/// attributed; `run_id == None` selects nothing.
///
/// `None` when the directory does not exist (nothing to link to) or
/// cannot be listed — a journal problem must never fail the session
/// export. Synchronous file I/O; offload via `spawn_blocking`.
pub fn session_audit_section(
    dir: &Path,
    session_id: &str,
    run_id: Option<&str>,
    tail: usize,
) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let files = match filar_core::audit::journal_files(dir) {
        Ok(files) => files,
        Err(e) => {
            tracing::warn!(error = %e, "audit section: journal directory not listable");
            return None;
        }
    };
    let mut own: Vec<AuditRecord> = Vec::new();
    for path in &files {
        match filar_core::audit::read_records(path) {
            Ok(records) => own.extend(records.into_iter().filter(|r| {
                r.session_id == session_id
                    && run_id.is_some_and(|run| r.run_id.as_deref() == Some(run))
            })),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "audit section: journal file skipped");
            }
        }
    }
    // Chronological even when the writer resumed the base file after an
    // indexed rollover (#700 review) — same rule as `load_recent`.
    own.sort_by(|a, b| a.ts.cmp(&b.ts));
    let mut section = format!(
        "\n## Audit journal\n\nJournal directory: `{}`. View it in filar: F1, then A (read-only).\n\n",
        dir.display()
    );
    if own.is_empty() {
        section.push_str("No journal records for this session.\n");
    } else {
        let start = own.len().saturating_sub(tail);
        section.push_str(&format!(
            "Last {} record(s) of this session:\n\n```text\n",
            own.len() - start
        ));
        for r in &own[start..] {
            section.push_str(&format_record_line(r, "·"));
            section.push('\n');
        }
        section.push_str("```\n");
    }
    Some(section)
}

/// Results of the viewer's background tasks, sent to the app through the
/// runner's channel (the `save_tx` pattern).
#[derive(Debug)]
pub enum AuditViewMsg {
    /// The journal load finished: records newest-first, plus the first
    /// read problem if any file or the directory itself failed. Carries
    /// the viewer generation it was started for (#700 review).
    Loaded {
        generation: u64,
        records: Vec<AuditRecord>,
        error: Option<String>,
    },
    /// The export finished: the written path, or the error. Carries the
    /// viewer generation it was started for (#700 review).
    Exported {
        generation: u64,
        result: Result<String, String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use filar_core::audit::{AuditDecisionSource, AuditTarget, AuditWriter};
    use filar_core::StaticSecretProvider;

    fn tmp_dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "filar-audit-view-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn record(session: &str, target: &str, decision: AuditDecision, command: &str) -> AuditRecord {
        let mut r = AuditRecord::new(
            session,
            AuditTarget {
                kind: "ssh".into(),
                name: target.into(),
                host: Some("10.0.0.1".into()),
                tags: vec![],
            },
            command,
            decision,
            AuditDecisionSource::User,
        );
        r.ts = "2026-01-02T03:04:05Z".into();
        r
    }

    fn viewer_with(records: Vec<AuditRecord>) -> AuditViewer {
        let mut v = AuditViewer::new(PathBuf::from("unused"));
        v.records = records;
        v.loading = false;
        v
    }

    #[test]
    fn decision_filter_selects_only_matching_records() {
        let mut v = viewer_with(vec![
            record("1", "web-1", AuditDecision::Denied, "rm -rf /srv"),
            record("1", "web-1", AuditDecision::Approved, "uptime"),
            record("1", "web-1", AuditDecision::Cancelled, "sleep 60"),
            record("1", "web-1", AuditDecision::Auto, "ls"),
        ]);
        assert_eq!(v.filtered().len(), 4, "no filter shows everything");
        v.decision = Some(AuditDecision::Denied);
        let f = v.filtered();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].command, "rm -rf /srv");
        v.decision = Some(AuditDecision::Cancelled);
        assert_eq!(v.filtered()[0].command, "sleep 60");
    }

    #[test]
    fn decision_cycle_visits_the_issue_filters_and_resets() {
        let mut v = viewer_with(vec![]);
        v.scroll = 5;
        v.cycle_decision();
        assert_eq!(v.decision, Some(AuditDecision::Approved));
        assert_eq!(v.scroll, 0, "a new filter starts at the top");
        v.cycle_decision();
        assert_eq!(v.decision, Some(AuditDecision::Denied));
        v.cycle_decision();
        assert_eq!(v.decision, Some(AuditDecision::Cancelled));
        v.cycle_decision();
        assert_eq!(v.decision, None);
    }

    #[test]
    fn target_filter_matches_kind_name_and_host_case_insensitively() {
        let mut v = viewer_with(vec![
            record("1", "web-1", AuditDecision::Approved, "uptime"),
            record("1", "db-1", AuditDecision::Approved, "vacuum"),
        ]);
        v.records[1].target.host = Some("192.168.7.7".into());
        v.target_query = "WEB".into();
        assert_eq!(v.filtered().len(), 1);
        assert_eq!(v.filtered()[0].target.name, "web-1");
        v.target_query = "192.168.7".into();
        assert_eq!(v.filtered()[0].target.name, "db-1", "host matches too");
        v.target_query = "ssh".into();
        assert_eq!(v.filtered().len(), 2, "kind matches too");
        v.target_query = "no-such-target".into();
        assert!(v.filtered().is_empty());
    }

    #[test]
    fn filters_combine() {
        let mut v = viewer_with(vec![
            record("1", "web-1", AuditDecision::Denied, "rm -rf /srv"),
            record("1", "db-1", AuditDecision::Denied, "drop table"),
            record("1", "web-1", AuditDecision::Approved, "uptime"),
        ]);
        v.decision = Some(AuditDecision::Denied);
        v.target_query = "web".into();
        let f = v.filtered();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].command, "rm -rf /srv");
    }

    #[test]
    fn line_format_carries_all_six_fields() {
        let mut r = record("1", "web-1", AuditDecision::Denied, "systemctl restart nginx");
        r.risk_score = Some(42);
        r.arbiter_verdict = Some("MISMATCH".into());
        let line = format_record_line(&r, "·");
        assert_eq!(
            line,
            "2026-01-02 03:04:05 · ssh:web-1 · denied · 42 · MISMATCH · systemctl restart nginx"
        );
    }

    #[test]
    fn line_format_marks_missing_optionals_and_short_ts() {
        let mut r = record("1", "web-1", AuditDecision::Approved, "uptime");
        r.ts = "not-a-timestamp".into();
        r.target.name = String::new();
        let line = format_record_line(&r, "-");
        assert_eq!(line, "not-a-timestamp - ssh - approved - - - - - uptime");
    }

    #[test]
    fn line_format_survives_a_multibyte_timestamp() {
        let mut r = record("1", "web-1", AuditDecision::Approved, "uptime");
        // Long enough in bytes, but byte 10 sits inside a multi-byte char:
        // the checked slices must fall back to the raw stamp, not panic.
        r.ts = "2026-01-0\u{044f}T03:04:05Z".into();
        let line = format_record_line(&r, "-");
        assert!(line.starts_with("2026-01-0\u{044f}T03:04:05Z - "), "raw ts kept: {line}");
    }

    #[test]
    fn load_recent_is_newest_first_and_bounded() {
        let dir = tmp_dir("load");
        let mut w = AuditWriter::new(&dir);
        for day in ["2026-01-01", "2026-01-02"] {
            for h in ["01", "02", "03"] {
                let mut r = record("1", "web-1", AuditDecision::Approved, &format!("echo {day}-{h}"));
                r.ts = format!("{day}T{h}:00:00Z");
                w.append(&r, None).unwrap();
            }
        }
        let (records, error) = load_recent(&dir, 4);
        assert!(error.is_none());
        let commands: Vec<&str> = records.iter().map(|r| r.command.as_str()).collect();
        assert_eq!(
            commands,
            ["echo 2026-01-02-03", "echo 2026-01-02-02", "echo 2026-01-02-01", "echo 2026-01-01-03"],
            "newest first across files, cut at the limit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_recent_surfaces_a_bad_file_but_keeps_the_rest() {
        let dir = tmp_dir("loadbad");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("audit-2026-01-01.jsonl"), "not json\n").unwrap();
        let mut w = AuditWriter::new(&dir);
        let mut r = record("1", "web-1", AuditDecision::Approved, "uptime");
        r.ts = "2026-01-02T03:04:05Z".into();
        w.append(&r, None).unwrap();
        let (records, error) = load_recent(&dir, 100);
        assert_eq!(records.len(), 1, "the good file still loads");
        assert!(error.is_some_and(|e| e.contains("audit-2026-01-01.jsonl")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_recent_orders_records_when_the_writer_resumed_the_base_file() {
        // A chain-mode switch rolls over to .1 and back (#696): the base
        // file holds 01:00 and 03:00, .1 holds 02:00. File order alone
        // would pick 02:00 as the newest — the timestamp order must win.
        let dir = tmp_dir("resumed");
        std::fs::create_dir_all(&dir).unwrap();
        let line = |h: &str, cmd: &str| {
            let mut r = record("1", "web-1", AuditDecision::Approved, cmd);
            r.ts = format!("2026-01-02T{h}:00:00Z");
            r.run_id = Some("run-a".into());
            serde_json::to_string(&r).unwrap()
        };
        std::fs::write(
            dir.join("audit-2026-01-02.jsonl"),
            format!("{}\n{}\n", line("01", "echo first"), line("03", "echo last")),
        )
        .unwrap();
        std::fs::write(
            dir.join("audit-2026-01-02.1.jsonl"),
            format!("{}\n", line("02", "echo middle")),
        )
        .unwrap();
        let (records, error) = load_recent(&dir, 1);
        assert!(error.is_none());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].command, "echo last", "newest by ts, not by file");
        let section = session_audit_section(&dir, "1", Some("run-a"), 1).unwrap();
        assert!(section.contains("echo last"));
        assert!(!section.contains("echo middle"), "tail is chronological too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_recent_keeps_only_the_newest_candidates_across_files() {
        // The bounded scan must still pick the globally newest records:
        // base holds 01:00 and 04:00, .1 holds 02:00 and 03:00.
        let dir = tmp_dir("bounded");
        std::fs::create_dir_all(&dir).unwrap();
        let line = |h: &str, cmd: &str| {
            let mut r = record("1", "web-1", AuditDecision::Approved, cmd);
            r.ts = format!("2026-01-02T{h}:00:00Z");
            serde_json::to_string(&r).unwrap()
        };
        std::fs::write(
            dir.join("audit-2026-01-02.jsonl"),
            format!("{}\n{}\n", line("01", "echo a"), line("04", "echo d")),
        )
        .unwrap();
        std::fs::write(
            dir.join("audit-2026-01-02.1.jsonl"),
            format!("{}\n{}\n", line("02", "echo b"), line("03", "echo c")),
        )
        .unwrap();
        let (records, error) = load_recent(&dir, 2);
        assert!(error.is_none());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].command, "echo d");
        assert_eq!(records[1].command, "echo c");

        // Equal timestamps keep the stable-sort behaviour: the
        // later-scanned (indexed) file wins the single slot.
        std::fs::write(
            dir.join("audit-2026-01-02.jsonl"),
            format!("{}\n", line("05", "echo same-base")),
        )
        .unwrap();
        std::fs::write(
            dir.join("audit-2026-01-02.1.jsonl"),
            format!("{}\n", line("05", "echo same-indexed")),
        )
        .unwrap();
        let (records, error) = load_recent(&dir, 1);
        assert!(error.is_none());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].command, "echo same-indexed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_writes_masked_records_chronologically() {
        let dir = tmp_dir("export");
        let provider = StaticSecretProvider::with_secrets(
            [("$FILAR_SECRET_TOKEN".to_string(), "hunter2-export-secret".to_string())].into(),
        );
        let mut w = AuditWriter::new(&dir);
        for (h, cmd) in [
            ("01", "curl -H 'Bearer hunter2-export-secret' https://api.example.com"),
            ("02", "echo done"),
        ] {
            let mut r = record("1", "web-1", AuditDecision::Approved, cmd);
            r.ts = format!("2026-01-02T{h}:00:00Z");
            w.append(&r, Some(&provider)).unwrap();
        }
        let (records, _) = load_recent(&dir, 100);
        let out_dir = tmp_dir("exportout");
        let path = export_records(&out_dir, &records).unwrap();
        assert!(path.file_name().unwrap().to_string_lossy().starts_with("audit-export-"));
        let data = std::fs::read_to_string(&path).unwrap();
        assert!(!data.contains("hunter2-export-secret"), "export must stay masked");
        assert!(data.contains("FILAR_SECRET_TOKEN"), "mask names the slot");
        let lines: Vec<AuditRecord> = data
            .lines()
            .map(|l| AuditRecord::parse_line(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ts < lines[1].ts, "export is chronological");
        // The journal itself is untouched by the export.
        assert!(path.parent() != Some(dir.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn export_never_overwrites_an_existing_file() {
        let out_dir = tmp_dir("exportcollide");
        let records = vec![record("1", "web-1", AuditDecision::Approved, "uptime")];
        let p1 = export_records(&out_dir, &records).unwrap();
        let p2 = export_records(&out_dir, &records).unwrap();
        assert_ne!(p1, p2, "a same-second export gets its own file");
        assert!(p1.exists() && p2.exists());
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn session_section_links_the_journal_and_tails_only_this_session() {
        let dir = tmp_dir("section");
        let mut w = AuditWriter::new(&dir);
        for i in 0..5 {
            let mut r = record("7", "web-1", AuditDecision::Approved, &format!("echo own-{i}"));
            r.ts = format!("2026-01-02T0{i}:00:00Z");
            r.run_id = Some("run-a".into());
            w.append(&r, None).unwrap();
        }
        let mut other = record("8", "web-1", AuditDecision::Denied, "echo foreign");
        other.run_id = Some("run-a".into());
        w.append(&other, None).unwrap();

        let section = session_audit_section(&dir, "7", Some("run-a"), 2).unwrap();
        assert!(section.contains(&dir.display().to_string()), "links the directory");
        assert!(section.contains("echo own-3") && section.contains("echo own-4"));
        assert!(!section.contains("echo own-2"), "only the tail");
        assert!(!section.contains("echo foreign"), "other sessions stay out");

        let empty = session_audit_section(&dir, "no-such-session", Some("run-a"), 2).unwrap();
        assert!(empty.contains("No journal records for this session."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_section_excludes_earlier_runs_and_legacy_records() {
        // Tab ids are process-local counters: an earlier run's tab "7" and
        // a legacy record without run_id must never enter this run's tail.
        let dir = tmp_dir("runs");
        let mut w = AuditWriter::new(&dir);
        let mut old = record("7", "web-1", AuditDecision::Approved, "echo old-run");
        old.run_id = Some("run-earlier".into());
        w.append(&old, None).unwrap();
        let legacy = record("7", "web-1", AuditDecision::Approved, "echo legacy");
        w.append(&legacy, None).unwrap();
        let mut own = record("7", "web-1", AuditDecision::Approved, "echo this-run");
        own.run_id = Some("run-a".into());
        w.append(&own, None).unwrap();

        let section = session_audit_section(&dir, "7", Some("run-a"), 10).unwrap();
        assert!(section.contains("echo this-run"));
        assert!(!section.contains("echo old-run"), "earlier run stays out");
        assert!(!section.contains("echo legacy"), "unattributable record stays out");
        assert!(section.contains("Last 1 record(s)"));

        let none = session_audit_section(&dir, "7", None, 10).unwrap();
        assert!(none.contains("No journal records for this session."), "no run id selects nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_section_is_none_without_a_journal_directory() {
        let dir = tmp_dir("sectionmissing").join("never-created");
        assert!(session_audit_section(&dir, "1", Some("run-a"), 2).is_none());
    }
}