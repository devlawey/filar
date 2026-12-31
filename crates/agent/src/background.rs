//! Background job registry and lifecycle for long-running commands.
//!
//! Jobs are scoped to an agent session (tab). `start_background_job` detaches
//! the process so agent tool-call timeouts apply only to status polls, not
//! job lifetime.
//!
//! **Local:** child is spawned via `tokio::process` (Unix: `setsid`); stdout/stderr
//! are captured in an in-memory buffer — no log files on disk.
//!
//! **SSH / pod (zero-install):** start uses `nohup sh -c … & echo $!` through
//! the executor; output is read via short `tail` polls against an ephemeral
//! `<dir>/filar-job-{session}-{id}.log` removed when the job finishes or is
//! cancelled. `<dir>` is chosen per session by a read-only probe — `$TMPDIR`,
//! then `/tmp`, then `/dev/shm`, the first that exists and is writable (#599)
//! — so read-only containers get an honest refusal instead of a job that
//! "exits" without output.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use filar_core::{CoreError, Result, SecretProvider};
use filar_transport::CommandExecutor;
use tracing::{debug, info, warn};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Lifecycle state of a background job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Running,
    Done { exit_code: i32 },
    Failed { exit_code: i32 },
    Cancelled,
}

impl JobState {
    fn label(&self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Done { .. } => "done",
            JobState::Failed { .. } => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}

/// When things happened to a job (#821). Moments, not durations: a snapshot
/// of a quiet job stays equal to the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTimes {
    /// When the job was started, for measuring.
    pub started: Instant,
    /// The same moment on the wall clock, for showing.
    pub started_at: SystemTime,
    /// When the job was **seen** finished or was cancelled. A remote job may
    /// have ended any time after the poll before.
    pub finished: Option<Instant>,
    /// When output last arrived; for a remote job, the last poll that brought
    /// something new.
    pub last_output: Option<Instant>,
    /// Remote jobs: when the agent last asked the host.
    pub last_poll: Option<Instant>,
}

impl JobTimes {
    /// A job started this moment.
    pub fn starting_now() -> Self {
        Self {
            started: Instant::now(),
            started_at: SystemTime::now(),
            finished: None,
            last_output: None,
            last_poll: None,
        }
    }
}

/// Moment of a local job's last output, shared with its pipe readers.
type OutputClock = Arc<Mutex<Option<Instant>>>;

fn touch(clock: &OutputClock) {
    *clock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// Metadata stored for each job in the session registry.
struct JobRecord {
    command: String,
    /// What the job is for, in the model's words; may be empty.
    explanation: String,
    times: JobTimes,
    /// Local jobs: written by the readers, copied to `times` on a snapshot.
    output_clock: Option<OutputClock>,
    pid: Option<u32>,
    state: JobState,
    /// Remote jobs: last polled tail. Local jobs use `output_buf`.
    output: String,
    /// Remote jobs: how many lines that tail was asked for.
    polled_lines: u32,
    /// Remote jobs: that tail was the whole log.
    polled_whole: bool,
    log_path: Option<String>,
    local_child: Option<tokio::process::Child>,
    output_buf: Option<Arc<Mutex<String>>>,
    /// Local jobs: stdout/stderr readers that have not reached EOF yet. The
    /// child can be reaped before its last output is read, so "exited" and
    /// "output complete" are separate facts (#431).
    readers_open: Option<Arc<AtomicUsize>>,
    /// Local jobs: `(name without $, value)` pairs injected into the child's
    /// environment (#749), kept in memory only to mask the job's output to
    /// display markers. Remote jobs are masked by the secret-wrapped
    /// executor at poll time and store nothing here.
    secrets: Vec<(String, String)>,
}

/// Per-session job table.
#[derive(Default)]
struct SessionJobs {
    next_num: u32,
    jobs: HashMap<String, JobRecord>,
    /// Remote jobs: directory for job logs, chosen by [`probe_log_dir`] before
    /// the first job and reused until [`reset_log_dir`] (#599).
    log_dir: Option<String>,
}

fn registry() -> &'static Mutex<HashMap<String, SessionJobs>> {
    static REG: OnceLock<Mutex<HashMap<String, SessionJobs>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_session<F, T>(session_id: &str, f: F) -> Result<T>
where
    F: FnOnce(&mut SessionJobs) -> Result<T>,
{
    let mut guard = registry()
        .lock()
        .map_err(|_| CoreError::Other("background job registry poisoned".into()))?;
    let session = guard
        .entry(session_id.to_string())
        .or_insert_with(SessionJobs::default);
    f(session)
}

fn job_id_for(session: &mut SessionJobs) -> String {
    session.next_num += 1;
    format!("job-{}", session.next_num)
}

fn remote_log_path(log_dir: &str, session_id: &str, job_id: &str) -> String {
    let dir = log_dir.trim_end_matches('/');
    format!("{dir}/filar-job-{session_id}-{job_id}.log")
}

/// Marker the log-directory probe prints before the chosen directory.
const LOG_DIR_MARKER: &str = "__FILAR_LOGDIR__=";
/// Marker the start command prints before the job's PID.
const PID_MARKER: &str = "__FILAR_PID__=";
/// Marker the start command prints when the log file cannot be created.
const LOG_FAILED_MARKER: &str = "__FILAR_LOG_FAILED__";

/// Read-only probe for a writable log directory: `$TMPDIR`, `/tmp`,
/// `/dev/shm`, first match wins. Uses only `test`, so nothing is created on
/// the host (invariant 1).
const LOG_DIR_PROBE: &str = "for __filar_d in \"${TMPDIR:-}\" /tmp /dev/shm; do \
     if [ -n \"$__filar_d\" ] && [ -d \"$__filar_d\" ] && [ -w \"$__filar_d\" ]; then \
     echo \"__FILAR_LOGDIR__=$__filar_d\"; break; fi; done; unset __filar_d";

/// Refusal when no candidate directory is writable (#599).
const NO_WRITABLE_DIR_MESSAGE: &str = "background job unavailable: no writable directory \
     for its log in this container or host (checked $TMPDIR, /tmp, /dev/shm) — run a short \
     command directly instead";

/// Clears the cached log directory of `session_id`, so the next remote job
/// probes again (#599).
///
/// Call it when the session's target changes under the same tab: a
/// reconnect, a transport swap, or a pod replaced by the Kubernetes executor
/// (`KubeExecEvent::PodChanged`). Running jobs keep their recorded log paths.
pub fn reset_log_dir(session_id: &str) {
    let _ = with_session(session_id, |session| {
        session.log_dir = None;
        Ok(())
    });
}

/// Runs [`LOG_DIR_PROBE`] and returns the chosen directory, or `None` when
/// none of the candidates is writable.
async fn probe_log_dir(executor: &dyn CommandExecutor) -> Result<Option<String>> {
    let result = executor.run(LOG_DIR_PROBE).await?;
    Ok(result
        .stdout
        .lines()
        .find_map(|line| line.trim_end().strip_prefix(LOG_DIR_MARKER))
        .map(str::to_string)
        .filter(|dir| !dir.is_empty()))
}

/// Cached log directory of the session, probing on first use.
async fn session_log_dir(executor: &dyn CommandExecutor, session_id: &str) -> Result<String> {
    if let Some(dir) = with_session(session_id, |session| Ok(session.log_dir.clone()))? {
        return Ok(dir);
    }
    let dir = probe_log_dir(executor)
        .await?
        .ok_or_else(|| CoreError::Other(NO_WRITABLE_DIR_MESSAGE.into()))?;
    debug!(session_id, dir = %dir, "background job log directory chosen");
    with_session(session_id, |session| {
        session.log_dir = Some(dir.clone());
        Ok(())
    })?;
    Ok(dir)
}

/// Escape a string for embedding in a single-quoted POSIX `sh -c` argument.
fn sh_single_quote(value: &str) -> String {
    if value.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/'
    }) {
        value.to_string()
    } else {
        let escaped = value.replace('\'', "'\\''");
        format!("'{escaped}'")
    }
}

// ---------------------------------------------------------------------------
// Local spawn helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn detach_from_controlling_tty(cmd: &mut tokio::process::Command) {
    unsafe {
        cmd.pre_exec(|| {
            extern "C" {
                fn setsid() -> i32;
            }
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
#[allow(dead_code)]
fn detach_from_controlling_tty(_cmd: &mut tokio::process::Command) {}

/// `CREATE_NO_WINDOW` process creation flag (`winbase.h`).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Give the job its own hidden console instead of filar's (Windows), so its
/// progress pane and direct console writes cannot paint over the TUI (#523).
#[cfg(windows)]
fn detach_from_parent_console(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// The PowerShell script a local background job runs: progress records are
/// silenced — they go to the console, never to the captured pipes (#523).
/// Referenced secrets become PowerShell variables for `$NAME` references,
/// initialised from the child's environment (injected via `Command::env`):
/// the value never appears in the `-Command` line, which a process observer
/// could read for the job's whole lifetime (#749 review).
/// Built on every platform so it is tested everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn powershell_job_script(command: &str, secrets: &[(String, String)]) -> String {
    let mut prelude = String::from("$ProgressPreference = 'SilentlyContinue'");
    for (name, _) in secrets {
        prelude.push_str(&format!("\n${name} = $env:{name}"));
    }
    format!("{prelude}\n{command}")
}

/// Decrements the open-reader count when a reader task ends, however it ends.
struct ReaderGuard(Arc<AtomicUsize>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

type LocalJob = (tokio::process::Child, Arc<Mutex<String>>, Arc<AtomicUsize>, OutputClock);

async fn spawn_local_job(command: &str, secrets: &[(String, String)]) -> Result<LocalJob> {
    let output_buf = Arc::new(Mutex::new(String::new()));
    let readers_open = Arc::new(AtomicUsize::new(0));
    let output_clock = OutputClock::default();

    #[cfg(windows)]
    let mut cmd = {
        let script = powershell_job_script(command, secrets);
        let mut c = tokio::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        detach_from_parent_console(&mut c);
        c
    };
    #[cfg(unix)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", command]);
        c
    };

    // Referenced secrets reach the child as real environment variables:
    // `$FILAR_SECRET_N` expands from the environment, nothing is spliced
    // into the command text, and the variables die with the child (#749).
    for (name, value) in secrets {
        cmd.env(name, value);
    }

    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    detach_from_controlling_tty(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::Other(format!("failed to start background job: {e}")))?;

    let pid = child.id();
    debug!(?pid, "local background job spawned");

    if let Some(mut stdout) = child.stdout.take() {
        let buf = output_buf.clone();
        readers_open.fetch_add(1, AtomicOrdering::AcqRel);
        let guard = ReaderGuard(readers_open.clone());
        let clock = output_clock.clone();
        tokio::spawn(async move {
            let _guard = guard;
            use tokio::io::AsyncReadExt;
            let mut chunk = [0u8; 4096];
            loop {
                match stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        touch(&clock);
                        let text = String::from_utf8_lossy(&chunk[..n]);
                        if let Ok(mut guard) = buf.lock() {
                            guard.push_str(&text);
                        }
                    }
                }
            }
        });
    }

    if let Some(mut stderr) = child.stderr.take() {
        let buf = output_buf.clone();
        readers_open.fetch_add(1, AtomicOrdering::AcqRel);
        let guard = ReaderGuard(readers_open.clone());
        let clock = output_clock.clone();
        tokio::spawn(async move {
            let _guard = guard;
            use tokio::io::AsyncReadExt;
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        touch(&clock);
                        let text = String::from_utf8_lossy(&chunk[..n]);
                        if let Ok(mut guard) = buf.lock() {
                            if !guard.is_empty() && !guard.ends_with("[stderr] ") {
                                // prefix stderr chunks once per read batch
                            }
                            guard.push_str(&text);
                        }
                    }
                }
            }
        });
    }

    Ok((child, output_buf, readers_open, output_clock))
}

fn refresh_local_job(record: &mut JobRecord) {
    if !matches!(record.state, JobState::Running) {
        return;
    }
    let Some(ref mut child) = record.local_child else {
        return;
    };
    match child.try_wait() {
        Ok(Some(status)) => {
            let code = status.code().unwrap_or(-1);
            record.state = if status.success() {
                JobState::Done { exit_code: code }
            } else {
                JobState::Failed { exit_code: code }
            };
            record.local_child = None;
            record.pid = None;
            record.times.finished = Some(Instant::now());
        }
        Ok(None) => {}
        Err(e) => {
            warn!(error = %e, "try_wait failed for background job");
        }
    }
}

fn local_output_snapshot(record: &JobRecord) -> String {
    let growing = readers_still_open(record);
    if let Some(ref buf) = record.output_buf {
        if let Ok(guard) = buf.lock() {
            return visible_local_output(&guard, &record.secrets, growing);
        }
    }
    visible_local_output(&record.output, &record.secrets, growing)
}

/// Whether a local job's output may still grow: its stdout/stderr readers
/// have not reached EOF yet.
fn readers_still_open(record: &JobRecord) -> bool {
    record
        .readers_open
        .as_ref()
        .is_some_and(|open| open.load(AtomicOrdering::Acquire) > 0)
}

/// Buffer content safe to show. While output may still grow, a trailing
/// suffix of the ORIGINAL text that is a proper prefix of a secret value is
/// withheld: the value can arrive split across reads, and a live snapshot
/// must not expose it in part. The suffix may begin inside a complete
/// match (self-overlapping values, or a second value overlapping the
/// first): the match is never split — it is shown whole, masked, and
/// everything after it stays withheld. Once the readers reach EOF a
/// remaining fragment can never complete, so it is released and masked
/// (#749).
fn visible_local_output(raw: &str, secrets: &[(String, String)], growing: bool) -> String {
    if !growing || secrets.is_empty() {
        return mask_job_secrets(raw, secrets);
    }
    let hold = withheld_suffix_len(raw, secrets);
    if hold == 0 {
        return mask_job_secrets(raw, secrets);
    }
    let mut end = raw.len() - hold;
    // Never split a complete match: if one straddles the holdback boundary,
    // show it whole (masked) and withhold everything after it — the tail of
    // the incomplete prefix is secret material and must not surface.
    for (start, span_end) in filar_transport::match_spans(raw, &secret_replacements(secrets)) {
        if start < end && span_end > end {
            end = span_end;
            break;
        }
    }
    mask_job_secrets(&raw[..end], secrets)
}

/// Length of the longest trailing suffix of `text` that is a proper prefix
/// of some secret value (0 when none). The result stays on a char boundary.
fn withheld_suffix_len(text: &str, secrets: &[(String, String)]) -> usize {
    let bytes = text.as_bytes();
    let mut hold = 0;
    for (_, value) in secrets {
        let v = value.as_bytes();
        let max = v.len().saturating_sub(1).min(bytes.len());
        for len in (hold + 1)..=max {
            if bytes.ends_with(&v[..len]) {
                hold = len;
            }
        }
    }
    while hold > 0 && !text.is_char_boundary(text.len() - hold) {
        hold -= 1;
    }
    hold
}

/// Mask a local job's secret values to their display markers
/// `‹secret NAME›` (#749, #750). Spans are matched on the original text
/// ([`filar_transport::mask_spans`]), so overlapping values cannot corrupt
/// each other's matches and inserted markers are never re-scanned.
/// In-memory only — nothing here is written to disk.
fn mask_job_secrets(text: &str, secrets: &[(String, String)]) -> String {
    filar_transport::mask_spans(text, &secret_replacements(secrets))
}

/// `(value, ‹secret name›)` replacement pairs for the masking helpers;
/// empty values are skipped.
fn secret_replacements(secrets: &[(String, String)]) -> Vec<(String, String)> {
    secrets
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(n, v)| (v.clone(), filar_core::secret_marker(n)))
        .collect()
}

// ---------------------------------------------------------------------------
// Remote (SSH) helpers
// ---------------------------------------------------------------------------

/// Result of one attempt to start a remote job.
#[derive(Debug, PartialEq, Eq)]
enum RemoteStart {
    /// The log was created and the job runs with this PID.
    Started(u32),
    /// The log file could not be created; the job was not started.
    LogNotWritable,
}

/// Shell command that starts `command` in the background with its output in
/// `log`.
///
/// The log is created first, in a subshell (a failed redirection on `:`
/// would otherwise end a non-interactive persistent shell), and the job is
/// started only if that worked. A failed redirect is thus reported as a
/// start error instead of surfacing later as a job that "exited" with no
/// output (#599).
///
/// The markers are spliced in unquoted: they must stay plain shell words
/// (checked by `markers_are_plain_shell_words`).
fn remote_start_command(log: &str, command: &str) -> String {
    let log_quoted = sh_single_quote(log);
    let command_quoted = sh_single_quote(command);
    format!(
        "if ( : > {log_quoted} ) 2>/dev/null; then nohup sh -c {command_quoted} \
         > {log_quoted} 2>&1 & echo \"{PID_MARKER}$!\"; else echo {LOG_FAILED_MARKER}; fi"
    )
}

async fn start_remote_job(
    executor: &dyn CommandExecutor,
    log: &str,
    command: &str,
) -> Result<RemoteStart> {
    let result = executor.run(&remote_start_command(log, command)).await?;
    parse_remote_start(&result.stdout)
}

fn parse_remote_start(stdout: &str) -> Result<RemoteStart> {
    for line in stdout.lines().map(str::trim) {
        if line == LOG_FAILED_MARKER {
            return Ok(RemoteStart::LogNotWritable);
        }
        if let Some(pid) = line.strip_prefix(PID_MARKER) {
            return pid.trim().parse().map(RemoteStart::Started).map_err(|_| {
                CoreError::Other(format!("failed to parse background job PID from: {pid:?}"))
            });
        }
    }
    Err(CoreError::Other(format!(
        "background job failed to start: unexpected shell output {:?}",
        stdout.trim()
    )))
}

/// Starts a remote job in the session's log directory.
///
/// If the log cannot be created there (the directory became read-only, the
/// pod behind the tab was replaced), the cached directory is dropped and the
/// probe runs once more before giving up with a clear start error (#599).
async fn start_remote_job_in_session(
    executor: &dyn CommandExecutor,
    session_id: &str,
    job_id: &str,
    command: &str,
) -> Result<(u32, String)> {
    let mut last_log = String::new();
    for attempt in 0..2 {
        let dir = session_log_dir(executor, session_id).await?;
        let log = remote_log_path(&dir, session_id, job_id);
        match start_remote_job(executor, &log, command).await? {
            RemoteStart::Started(pid) => return Ok((pid, log)),
            RemoteStart::LogNotWritable => {
                warn!(session_id, log = %log, attempt, "background job log not writable");
                reset_log_dir(session_id);
                last_log = log;
            }
        }
    }
    Err(CoreError::Other(format!(
        "background job failed to start: cannot create its log {last_log} (the directory \
         is not writable) — run a short command directly instead"
    )))
}

async fn poll_remote_job(
    executor: &dyn CommandExecutor,
    pid: u32,
    log_path: &str,
    tail_lines: u32,
) -> Result<(JobState, String, bool)> {
    let log_path = sh_single_quote(log_path);
    let poll_cmd = format!(
        "if kill -0 {pid} 2>/dev/null; then echo __FILAR_STATUS__=running; else \
         wait {pid} 2>/dev/null; ec=$?; echo __FILAR_STATUS__=finished; echo __FILAR_EXIT__=$ec; fi; \
         echo __FILAR_OUTPUT__; tail -n {tail_lines} {log_path} 2>/dev/null || true"
    );
    let result = executor.run(&poll_cmd).await?;
    let mut state = JobState::Running;
    let mut output = String::new();
    let mut in_output = false;
    let mut saw_finished = false;
    // Counted here: `output` below loses leading blank lines.
    let mut lines: u32 = 0;

    for line in result.stdout.lines() {
        if line.starts_with("__FILAR_STATUS__=running") {
            state = JobState::Running;
        } else if line.starts_with("__FILAR_STATUS__=finished") {
            saw_finished = true;
        } else if let Some(code_str) = line.strip_prefix("__FILAR_EXIT__=") {
            if let Ok(code) = code_str.trim().parse::<i32>() {
                state = if code == 0 {
                    JobState::Done { exit_code: code }
                } else {
                    JobState::Failed { exit_code: code }
                };
            }
        } else if line == "__FILAR_OUTPUT__" {
            in_output = true;
        } else if in_output {
            lines = lines.saturating_add(1);
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(line);
        }
    }

    if saw_finished && matches!(state, JobState::Running) {
        state = JobState::Failed { exit_code: -1 };
    }

    // Fewer lines than asked for: that was the whole log.
    Ok((state, output, lines < tail_lines))
}

async fn cancel_remote_job(
    executor: &dyn CommandExecutor,
    pid: u32,
    log_path: &str,
) -> Result<()> {
    let cmd = format!("kill {pid} 2>/dev/null; rm -f {}", sh_single_quote(log_path));
    executor.run(&cmd).await?;
    Ok(())
}

async fn cleanup_remote_log(executor: &dyn CommandExecutor, log_path: &str) {
    let _ = executor
        .run(&format!("rm -f {}", sh_single_quote(log_path)))
        .await;
}

// ---------------------------------------------------------------------------
// Public API (tool handlers)
// ---------------------------------------------------------------------------

/// Start a background job for `session_id`. Returns formatted tool output.
pub async fn start_job(
    session_id: &str,
    command: &str,
    is_local: bool,
    executor: &dyn CommandExecutor,
) -> Result<String> {
    start_job_with_secrets(session_id, command, is_local, executor, None).await
}

/// Start a background job, injecting referenced Ctrl+P secrets (#749).
///
/// **Local:** the secrets the command references become the child's real
/// environment variables (plus PowerShell variables on Windows); they die
/// with the child and are masked out of its captured output.
///
/// **Remote:** the command goes through the secret-wrapped executor, which
/// exports the variable in the persistent shell for the `nohup` spawn and
/// unsets it right after — the job keeps its inherited copy, the shell does
/// not keep the variable.
pub async fn start_job_with_secrets(
    session_id: &str,
    command: &str,
    is_local: bool,
    executor: &dyn CommandExecutor,
    secrets: Option<&dyn SecretProvider>,
) -> Result<String> {
    start_job_explained(session_id, command, "", is_local, executor, secrets).await
}

/// [`start_job_with_secrets`] that also records what the job is for: a
/// frontend shows `explanation` beside the command (#821). It is not sent to
/// the host.
pub async fn start_job_explained(
    session_id: &str,
    command: &str,
    explanation: &str,
    is_local: bool,
    executor: &dyn CommandExecutor,
    secrets: Option<&dyn SecretProvider>,
) -> Result<String> {
    // A masked-secret marker copied from earlier output is display text,
    // not the value — reject before anything starts, with an explanation
    // for the model (#750). Remote commands hit the same gate in the
    // secret-wrapped executor; this covers the local path too.
    if filar_core::contains_secret_marker(command) {
        return Err(CoreError::Other(
            "command contains a masked-secret marker (‹secret …›): it is a \
             display placeholder for a hidden value, not the value itself. \
             Do not copy it into commands or files — reference the secret \
             by its $FILAR_SECRET_N variable instead."
                .to_string(),
        ));
    }
    let job_id = with_session(session_id, |session| Ok(job_id_for(session)))?;
    let times = JobTimes::starting_now();
    let explanation = explanation.trim();

    let pid = if is_local {
        // Detection follows the local shell's case rules: PowerShell names
        // are case-insensitive, POSIX names are exact (#749 review).
        let syntax = if cfg!(windows) {
            filar_transport::ShellSyntax::PowerShell
        } else {
            filar_transport::ShellSyntax::Posix
        };
        let resolved = secrets
            .map(|p| filar_transport::referenced_secrets_for_syntax(command, p, syntax))
            .unwrap_or_default();
        let (child, output_buf, readers_open, output_clock) =
            spawn_local_job(command, &resolved).await?;
        let pid = child.id();
        with_session(session_id, |session| {
            session.jobs.insert(
                job_id.clone(),
                JobRecord {
                    command: command.to_string(),
                    explanation: explanation.to_string(),
                    times,
                    output_clock: Some(output_clock),
                    pid,
                    state: JobState::Running,
                    output: String::new(),
                    polled_lines: 0,
                    polled_whole: false,
                    log_path: None,
                    local_child: Some(child),
                    output_buf: Some(output_buf),
                    readers_open: Some(readers_open),
                    secrets: resolved,
                },
            );
            Ok(())
        })?;
        pid
    } else {
        let (pid, log_path) =
            start_remote_job_in_session(executor, session_id, &job_id, command).await?;
        with_session(session_id, |session| {
            session.jobs.insert(
                job_id.clone(),
                JobRecord {
                    command: command.to_string(),
                    explanation: explanation.to_string(),
                    times,
                    output_clock: None,
                    pid: Some(pid),
                    state: JobState::Running,
                    output: String::new(),
                    polled_lines: 0,
                    polled_whole: false,
                    log_path: Some(log_path),
                    local_child: None,
                    output_buf: None,
                    readers_open: None,
                    secrets: Vec::new(),
                },
            );
            Ok(())
        })?;
        Some(pid)
    };

    let pid_line = pid
        .map(|p| format!("\npid: {p}"))
        .unwrap_or_default();

    info!(session_id, job_id = %job_id, "background job started");
    Ok(format!(
        "Background job started.\njob_id: {job_id}{pid_line}\nstatus: running\n\
         Poll with background_job_status; cancel with cancel_background_job."
    ))
}

/// Whether a polled tail shows that a remote job wrote something since the
/// previous poll. The model may ask for another number of lines: the same log
/// then gives another text, and one tail is the end of the other (#821).
/// `old_whole`: the old tail was the whole log, so any line before it is new.
fn output_is_new(
    old: &str,
    (old_lines, old_whole): (u32, bool),
    new: &str,
    new_lines: u32,
) -> bool {
    if new.is_empty() || old == new {
        return false;
    }
    let is_end_of = |short: &str, long: &str| {
        !short.is_empty()
            && long
                .strip_suffix(short)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('\n'))
    };
    old_lines == new_lines
        || !(is_end_of(new, old) || (is_end_of(old, new) && !old_whole))
}

/// Poll job status (subject to executor timeout, not job lifetime).
pub async fn job_status(
    session_id: &str,
    job_id: &str,
    tail_lines: u32,
    is_local: bool,
    executor: &dyn CommandExecutor,
) -> Result<String> {
    if is_local {
        let snapshot = with_session(session_id, |session| {
            let record = session
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| CoreError::Other(format!("unknown job_id: {job_id}")))?;
            refresh_local_job(record);
            Ok((
                record.command.clone(),
                record.pid,
                record.state.clone(),
                local_output_snapshot(record),
            ))
        })?;
        let (command, pid, state, output) = snapshot;
        return Ok(format_status_response(job_id, &command, pid, &state, &output));
    }

    let (command, pid, state, log_path, cached_output) = with_session(session_id, |session| {
        let record = session
            .jobs
            .get(job_id)
            .ok_or_else(|| CoreError::Other(format!("unknown job_id: {job_id}")))?;
        Ok((
            record.command.clone(),
            record.pid,
            record.state.clone(),
            record.log_path.clone(),
            record.output.clone(),
        ))
    })?;

    if !matches!(state, JobState::Running) {
        return Ok(format_status_response(
            job_id,
            &command,
            pid,
            &state,
            &cached_output,
        ));
    }

    let Some(log) = log_path else {
        return Err(CoreError::Other(format!("job {job_id} has no remote log path")));
    };
    let Some(pid) = pid else {
        return Err(CoreError::Other(format!("job {job_id} has no pid")));
    };

    let (new_state, output, whole_log) = poll_remote_job(executor, pid, &log, tail_lines).await?;

    with_session(session_id, |session| {
        if let Some(record) = session.jobs.get_mut(job_id) {
            let now = Instant::now();
            record.times.last_poll = Some(now);
            let asked = (record.polled_lines, record.polled_whole);
            if output_is_new(&record.output, asked, &output, tail_lines) {
                record.times.last_output = Some(now);
            }
            record.state = new_state.clone();
            // `tail_lines = 0` asks for the state only: the last known tail
            // stays, for the panel and for the next comparison (#821).
            if !output.is_empty() {
                record.output = output.clone();
                record.polled_lines = tail_lines;
                record.polled_whole = whole_log;
            }
            if !matches!(record.state, JobState::Running) {
                record.pid = None;
                record.times.finished = Some(now);
            }
        }
        Ok(())
    })?;

    if !matches!(new_state, JobState::Running) {
        cleanup_remote_log(executor, &log).await;
    }

    Ok(format_status_response(
        job_id,
        &command,
        Some(pid),
        &new_state,
        &output,
    ))
}

fn format_status_response(
    job_id: &str,
    command: &str,
    pid: Option<u32>,
    state: &JobState,
    output: &str,
) -> String {
    let mut lines = vec![
        format!("job_id: {job_id}"),
        format!("status: {}", state.label()),
    ];
    if let Some(p) = pid {
        lines.push(format!("pid: {p}"));
    }
    lines.push(format!("command: {command}"));
    match state {
        JobState::Done { exit_code } => lines.push(format!("exit_code: {exit_code}")),
        JobState::Failed { exit_code } => lines.push(format!("exit_code: {exit_code}")),
        _ => {}
    }
    if output.trim().is_empty() {
        lines.push("(no output yet)".to_string());
    } else {
        lines.push("--- output (tail) ---".to_string());
        lines.push(output.to_string());
    }
    lines.join("\n")
}

/// Cancel a running background job.
pub async fn cancel_job(
    session_id: &str,
    job_id: &str,
    is_local: bool,
    executor: &dyn CommandExecutor,
) -> Result<String> {
    let (pid, log_path, state) = with_session(session_id, |session| {
        let record = session
            .jobs
            .get(job_id)
            .ok_or_else(|| CoreError::Other(format!("unknown job_id: {job_id}")))?;
        Ok((
            record.pid,
            record.log_path.clone(),
            record.state.clone(),
        ))
    })?;

    if !matches!(state, JobState::Running) {
        return Ok(format!(
            "job_id: {job_id}\nstatus: {}\n(already finished — nothing to cancel)",
            state.label()
        ));
    }

    if is_local {
        with_session(session_id, |session| {
            if let Some(record) = session.jobs.get_mut(job_id) {
                if let Some(ref mut child) = record.local_child {
                    let _ = child.start_kill();
                }
                record.state = JobState::Cancelled;
                record.times.finished = Some(Instant::now());
                record.local_child = None;
                record.pid = None;
            }
            Ok(())
        })?;
    } else {
        let Some(pid) = pid else {
            return Err(CoreError::Other(format!("job {job_id} has no pid")));
        };
        if let Some(ref log) = log_path {
            cancel_remote_job(executor, pid, log).await?;
        } else {
            executor.run(&format!("kill {pid} 2>/dev/null")).await?;
        }
        with_session(session_id, |session| {
            if let Some(record) = session.jobs.get_mut(job_id) {
                record.state = JobState::Cancelled;
                record.times.finished = Some(Instant::now());
                record.pid = None;
            }
            Ok(())
        })?;
    }

    info!(session_id, job_id, "background job cancelled");
    Ok(format!("job_id: {job_id}\nstatus: cancelled"))
}

/// List active (and recent) jobs for the session.
pub fn list_jobs(session_id: &str) -> Result<String> {
    with_session(session_id, |session| {
        if session.jobs.is_empty() {
            return Ok("No background jobs for this session.".to_string());
        }
        let mut lines = vec!["Background jobs:".to_string()];
        for (id, job) in &session.jobs {
            let pid = job
                .pid
                .map(|p| format!(" pid={p}"))
                .unwrap_or_default();
            lines.push(format!("- {id}: {}{}", job.state.label(), pid));
        }
        Ok(lines.join("\n"))
    })
}

/// Read-only view of one background job, for frontends (#431).
///
/// The job table lives inside the agent and the model only sees it through
/// tool results; [`snapshot`] is the channel a UI reads it through. Taking a
/// snapshot never sends anything to a host: a local job's state and output
/// come from the in-process child and buffer, a remote job's from the
/// agent's **last** `background_job_status` poll (hence [`JobSnapshot::remote`]
/// — its state may be stale, and polling on the UI's behalf would be a
/// command on the host outside the confirm gate).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSnapshot {
    /// Job id within its session (`job-N`).
    pub job_id: String,
    /// Command the job runs.
    pub command: String,
    /// What the job is for, as the model explained it; may be empty (#821).
    pub explanation: String,
    /// When it started, last wrote something, was last polled, ended (#821).
    pub times: JobTimes,
    /// Lifecycle state (for remote jobs: as of the last poll).
    pub state: JobState,
    /// Last `tail_lines` lines of output.
    pub output_tail: String,
    /// `true` for a job on a remote host (state as of the last poll).
    pub remote: bool,
    /// `false` while a local job's output may still grow: its stdout/stderr
    /// readers have not reached EOF, even if the process already exited.
    /// A frontend keeps refreshing until this is `true`. Always `true` for
    /// remote jobs (their output is what the last poll with output returned).
    pub output_settled: bool,
}

/// Snapshot every job of `session_id`, oldest first (#431).
///
/// Unknown sessions yield an empty list. Only the in-memory registry is
/// read — see [`JobSnapshot`] for why no host is ever contacted here.
pub fn snapshot(session_id: &str, tail_lines: usize) -> Vec<JobSnapshot> {
    let Ok(mut guard) = registry().lock() else {
        return Vec::new();
    };
    let Some(session) = guard.get_mut(session_id) else {
        return Vec::new();
    };
    let mut jobs: Vec<(u32, JobSnapshot)> = session
        .jobs
        .iter_mut()
        .map(|(id, record)| {
            refresh_local_job(record);
            // One observation of the reader state drives both the holdback
            // and the settled flag: a tail that withheld a fragment must
            // never be reported as settled, or the frontend would stop
            // polling before the EOF release (#749 review).
            let growing = readers_still_open(record);
            let output_tail = local_output_tail(record, tail_lines, growing);
            if let Some(clock) = &record.output_clock {
                record.times.last_output = *clock.lock().unwrap_or_else(|e| e.into_inner());
            }
            let output_settled = !growing;
            let num = id
                .strip_prefix("job-")
                .and_then(|n| n.parse().ok())
                .unwrap_or(u32::MAX);
            (
                num,
                JobSnapshot {
                    job_id: id.clone(),
                    command: record.command.clone(),
                    explanation: record.explanation.clone(),
                    times: record.times,
                    state: record.state.clone(),
                    output_tail,
                    remote: record.log_path.is_some(),
                    output_settled,
                },
            )
        })
        .collect();
    jobs.sort_by_key(|(num, _)| *num);
    jobs.into_iter().map(|(_, snap)| snap).collect()
}

/// Last `tail_lines` lines of a job's output. Secret values are masked
/// before the tail is cut (#749): cutting first could split a value at the
/// boundary and leak a fragment that no longer matches for masking. With
/// no secrets there is nothing to mask or withhold — the tail is taken
/// directly from the locked buffer, without copying it whole. `growing`
/// is the caller's single observation of the reader state, shared with
/// the snapshot's settled flag.
fn local_output_tail(record: &JobRecord, tail_lines: usize, growing: bool) -> String {
    if let Some(ref buf) = record.output_buf {
        if let Ok(guard) = buf.lock() {
            if record.secrets.is_empty() {
                return last_lines(&guard, tail_lines);
            }
            let visible = visible_local_output(&guard, &record.secrets, growing);
            return last_lines(&visible, tail_lines);
        }
    }
    let visible = visible_local_output(&record.output, &record.secrets, growing);
    last_lines(&visible, tail_lines)
}

/// Last `n` lines of `text` (without a trailing newline).
///
/// Scans backwards from the end, so the cost is the size of the tail, not
/// of the whole text — a noisy job's buffer only grows.
fn last_lines(text: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let start = body
        .rmatch_indices('\n')
        .nth(n - 1)
        .map_or(0, |(i, _)| i + 1);
    body[start..].lines().collect::<Vec<_>>().join("\n")
}

/// Human-readable command string for confirm dialog / events.
pub fn confirm_command_for_start(command: &str) -> String {
    format!("start_background_job: {command}")
}

pub fn confirm_command_for_cancel(job_id: &str, pid: Option<u32>) -> String {
    match pid {
        Some(p) => format!("cancel_background_job {job_id} (kill {p})"),
        None => format!("cancel_background_job {job_id}"),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use filar_transport::CommandResult;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    /// Progress is silenced before the job's command runs (#523).
    #[test]
    fn powershell_job_script_silences_progress_first() {
        let script = powershell_job_script("Test-NetConnection 10.0.0.1", &[]);
        assert_eq!(
            script,
            "$ProgressPreference = 'SilentlyContinue'\nTest-NetConnection 10.0.0.1"
        );
    }

    /// Referenced secrets become PowerShell variables before the command,
    /// initialised from the child environment — the value itself never
    /// appears in the script (the `-Command` line) (#749).
    #[test]
    fn powershell_job_script_sets_secret_variables() {
        let secrets = vec![("FILAR_SECRET_1".to_string(), "x'y".to_string())];
        let script = powershell_job_script("Write-Output $FILAR_SECRET_1", &secrets);
        assert_eq!(
            script,
            "$ProgressPreference = 'SilentlyContinue'\n$FILAR_SECRET_1 = $env:FILAR_SECRET_1\nWrite-Output $FILAR_SECRET_1"
        );
        assert!(!script.contains("x'y"), "value on the command line: {script}");
    }

    struct MockExecutor {
        responses: StdMutex<Vec<CommandResult>>,
        commands: StdMutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl CommandExecutor for MockExecutor {
        async fn run(&self, command: &str) -> Result<CommandResult> {
            self.commands.lock().unwrap().push(command.to_string());
            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                Ok(CommandResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: Duration::from_millis(1),
                    cwd: None,
                })
            } else {
                Ok(responses.remove(0))
            }
        }

        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    fn ok(stdout: &str) -> CommandResult {
        CommandResult {
            stdout: stdout.into(),
            stderr: String::new(),
            exit_code: Some(0),
            duration: Duration::from_millis(1),
            cwd: None,
        }
    }

    fn mock(responses: Vec<CommandResult>) -> MockExecutor {
        MockExecutor {
            responses: StdMutex::new(responses),
            commands: StdMutex::new(vec![]),
        }
    }

    use std::sync::atomic::{AtomicU32, Ordering};

    static TEST_SESSION_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn test_session() -> String {
        let n = TEST_SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("test-{}-{n}", std::process::id())
    }

    #[tokio::test]
    async fn unknown_job_id_status_errors() {
        let exec = MockExecutor {
            responses: StdMutex::new(vec![]),
            commands: StdMutex::new(vec![]),
        };
        let sid = test_session();
        let err = job_status(&sid, "job-999", 20, false, &exec)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown job_id"));
    }

    #[tokio::test]
    async fn unknown_job_id_cancel_errors() {
        let exec = MockExecutor {
            responses: StdMutex::new(vec![]),
            commands: StdMutex::new(vec![]),
        };
        let sid = test_session();
        let err = cancel_job(&sid, "job-999", false, &exec)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown job_id"));
    }

    #[tokio::test]
    async fn remote_start_status_cancel_lifecycle() {
        let sid = test_session();
        let exec = MockExecutor {
            responses: StdMutex::new(vec![
                ok("__FILAR_LOGDIR__=/tmp\n"),
                CommandResult {
                    stdout: "__FILAR_PID__=12345\n".into(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: Duration::from_millis(1),
                    cwd: None,
                },
                CommandResult {
                    stdout: "__FILAR_STATUS__=running\n__FILAR_OUTPUT__\nline1\n".into(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: Duration::from_millis(1),
                    cwd: None,
                },
                CommandResult {
                    stdout: "__FILAR_STATUS__=finished\n__FILAR_EXIT__=0\n__FILAR_OUTPUT__\ndone\n"
                        .into(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: Duration::from_millis(1),
                    cwd: None,
                },
                CommandResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: Duration::from_millis(1),
                    cwd: None,
                },
            ]),
            commands: StdMutex::new(vec![]),
        };

        let start_out = start_job(&sid, "sleep 10", false, &exec)
            .await
            .unwrap();
        assert!(start_out.contains("job_id: job-"));
        assert!(start_out.contains("pid: 12345"));
        assert!(start_out.contains("running"));

        let status_running = job_status(&sid, "job-1", 20, false, &exec)
            .await
            .unwrap();
        assert!(status_running.contains("status: running"));
        assert!(status_running.contains("line1"));

        let status_done = job_status(&sid, "job-1", 20, false, &exec)
            .await
            .unwrap();
        assert!(status_done.contains("status: done"));
        assert!(status_done.contains("done"));

        let cmds = exec.commands.lock().unwrap();
        assert_eq!(cmds[0], LOG_DIR_PROBE);
        assert!(cmds[1].contains("nohup sh -c"));
        assert!(cmds.iter().any(|c| c.contains("rm -f")));
        let times = snapshot(&sid, 10).remove(0).times;
        assert!(times.finished.is_some() && times.last_poll == times.finished);
        assert_eq!(times.last_output, times.last_poll, "the last poll brought new output");
    }

    #[test]
    fn snapshot_of_unknown_session_is_empty() {
        assert!(snapshot(&test_session(), 10).is_empty());
    }

    #[tokio::test]
    async fn a_poll_without_lines_keeps_the_last_output_and_its_age() {
        let sid = test_session();
        let running = |tail: &str| {
            ok(&format!("__FILAR_STATUS__=running\n__FILAR_OUTPUT__\n{tail}"))
        };
        let exec = MockExecutor {
            responses: StdMutex::new(vec![
                ok("__FILAR_LOGDIR__=/tmp\n"),
                ok("__FILAR_PID__=4242\n"),
                running("b\nc\n"),
                running(""),
                running("a\nb\nc\n"),
                running("a\nb\nc\nd\n"),
                running("\ne\n"),
                running("a\nb\nc\nd\n\ne\n"),
            ]),
            commands: StdMutex::new(vec![]),
        };
        start_job(&sid, "sleep 9", false, &exec).await.unwrap();
        let seen = || {
            let jobs = snapshot(&sid, 10);
            (jobs[0].output_tail.clone(), jobs[0].times.last_output)
        };
        job_status(&sid, "job-1", 2, false, &exec).await.unwrap();
        let first = seen();
        assert!(first.1.is_some());
        let reply = job_status(&sid, "job-1", 0, false, &exec).await.unwrap();
        assert!(!reply.contains("b\nc"), "the model gets what it asked for: {reply}");
        assert_eq!(seen(), first);
        job_status(&sid, "job-1", 50, false, &exec).await.unwrap();
        assert_eq!(seen().1, first.1, "the log did not grow");
        let before = Instant::now();
        job_status(&sid, "job-1", 50, false, &exec).await.unwrap();
        assert!(seen().1 >= Some(before), "now it did");
        // A full tail that starts with a blank line is not the whole log.
        let last = |lines| job_status(&sid, "job-1", lines, false, &exec);
        last(2).await.unwrap();
        let blank = seen().1;
        last(50).await.unwrap();
        assert_eq!(seen().1, blank);
    }

    #[test]
    fn another_tail_length_is_not_new_output() {
        let output_is_new_whole = |old: &str, asked, new: &str, lines| {
            super::output_is_new(old, (asked, true), new, lines)
        };
        let output_is_new = |old: &str, asked, new: &str, lines| {
            super::output_is_new(old, (asked, false), new, lines)
        };
        assert!(!output_is_new("b\nc", 2, "a\nb\nc", 3), "more of the same log");
        assert!(!output_is_new("a\nb\nc", 3, "c", 1), "less of it");
        assert!(!output_is_new("c", 1, "c", 1));
        assert!(!output_is_new("c", 1, "", 1));
        assert!(output_is_new("", 1, "c", 1), "the first output");
        assert!(output_is_new("b\nc", 2, "b\nc\nd", 3));
        assert!(output_is_new("c", 1, "b\ncc", 2), "a line's end is not a line");
        // The whole log was seen, so a repeated line is output too.
        assert!(output_is_new_whole("w", 20, "w\nw", 50));
        assert!(!output_is_new_whole("w\nw", 50, "w", 1), "less of it");
        assert!(output_is_new("a", 5, "a\na", 5));
    }

    #[test]
    fn last_lines_keeps_the_tail() {
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc");
        assert_eq!(last_lines("a", 5), "a");
        assert_eq!(last_lines("", 5), "");
        assert_eq!(last_lines("a\r\nb\r\n", 1), "b");
        assert_eq!(last_lines("a\n\nb", 2), "\nb");
        assert_eq!(last_lines("a\nb", 0), "");
    }

    #[tokio::test]
    async fn snapshot_reflects_remote_jobs_without_touching_the_host() {
        let sid = test_session();
        let exec = MockExecutor {
            responses: StdMutex::new(vec![
                ok("__FILAR_LOGDIR__=/tmp\n"),
                ok("__FILAR_PID__=4242\n"),
            ]),
            commands: StdMutex::new(vec![]),
        };
        start_job(&sid, "sleep 100", false, &exec).await.unwrap();
        let sent_before = exec.commands.lock().unwrap().len();

        let snaps = snapshot(&sid, 10);
        assert_eq!(exec.commands.lock().unwrap().len(), sent_before, "snapshot must not run commands");
        assert_eq!(snaps[0].job_id, "job-1");
        assert_eq!(snaps[0].command, "sleep 100");
        assert_eq!(snaps[0].state, JobState::Running);
        assert!(snaps[0].remote);
        assert!(snaps[0].output_settled, "remote output is whatever was polled");
        assert_eq!(snaps[0].times.last_poll, None, "nobody has asked the host yet");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_output_is_settled_only_after_the_readers_finish() {
        let sid = test_session();
        let exec = MockExecutor {
            responses: StdMutex::new(vec![]),
            commands: StdMutex::new(vec![]),
        };
        start_job(&sid, "printf 'one\\ntwo\\n'", true, &exec).await.unwrap();
        // Wait (bounded) for exit and EOF on both pipes.
        let mut snap = snapshot(&sid, 10).remove(0);
        for _ in 0..200 {
            if snap.output_settled && snap.state != JobState::Running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            snap = snapshot(&sid, 10).remove(0);
        }
        assert_eq!(snap.state, JobState::Done { exit_code: 0 });
        assert!(snap.output_settled);
        assert_eq!(snap.output_tail, "one\ntwo", "final output is complete once settled");
    }

    #[tokio::test]
    async fn snapshot_orders_jobs_numerically() {
        let sid = test_session();
        let exec = MockExecutor {
            responses: StdMutex::new(vec![]),
            commands: StdMutex::new(vec![]),
        };
        #[cfg(unix)]
        let cmd = "sleep 60";
        #[cfg(windows)]
        let cmd = "Start-Sleep -Seconds 60";
        for _ in 0..11 {
            start_job(&sid, cmd, true, &exec).await.unwrap();
        }
        let ids: Vec<String> = snapshot(&sid, 1).into_iter().map(|s| s.job_id).collect();
        assert_eq!(ids.first().map(String::as_str), Some("job-1"));
        assert_eq!(ids.get(1).map(String::as_str), Some("job-2"));
        assert_eq!(ids.last().map(String::as_str), Some("job-11"));
        assert!(snapshot(&sid, 1).iter().all(|s| !s.remote));
        for id in ids {
            cancel_job(&sid, &id, true, &exec).await.unwrap();
        }
    }

    #[test]
    fn list_empty_session() {
        let sid = test_session();
        let out = list_jobs(&sid).unwrap();
        assert!(out.contains("No background jobs"));
    }

    #[tokio::test]
    async fn local_start_and_cancel() {
        let sid = test_session();
        let exec = MockExecutor {
            responses: StdMutex::new(vec![]),
            commands: StdMutex::new(vec![]),
        };

        #[cfg(unix)]
        let cmd = "sleep 60";
        #[cfg(windows)]
        let cmd = "Start-Sleep -Seconds 60";

        let start_out = start_job(&sid, cmd, true, &exec).await.unwrap();
        assert!(start_out.contains("job_id: job-1"));
        assert!(start_out.contains("running"));

        let cancel_out = cancel_job(&sid, "job-1", true, &exec).await.unwrap();
        assert!(cancel_out.contains("cancelled"));

        let list = list_jobs(&sid).unwrap();
        assert!(list.contains("job-1"));
        assert!(list.contains("cancelled"));
    }

    // --- #599: log directory for remote jobs ---------------------------------

    /// On a plain SSH host without `$TMPDIR` the probe yields `/tmp`: the log
    /// path and the commands are the same as before #599.
    #[tokio::test]
    async fn ssh_host_with_writable_tmp_keeps_the_tmp_log_path() {
        let sid = test_session();
        let exec = mock(vec![ok("__FILAR_LOGDIR__=/tmp\n"), ok("__FILAR_PID__=77\n")]);
        start_job(&sid, "sleep 5", false, &exec).await.unwrap();
        let cmds = exec.commands.lock().unwrap().clone();
        assert_eq!(cmds.len(), 2);
        assert!(cmds[0].contains("${TMPDIR:-}\" /tmp /dev/shm"), "{}", cmds[0]);
        let log = format!("/tmp/filar-job-{sid}-job-1.log");
        assert!(cmds[1].contains(&format!("( : > {log} )")), "{}", cmds[1]);
        assert!(cmds[1].contains(&format!("> {log} 2>&1 &")), "{}", cmds[1]);
    }

    #[test]
    fn probe_only_tests_and_never_writes() {
        assert!(LOG_DIR_PROBE.contains("[ -d \"$__filar_d\" ] && [ -w \"$__filar_d\" ]"));
        for writer in ["mkdir", "touch", ">", "rm "] {
            assert!(!LOG_DIR_PROBE.contains(writer), "probe must be read-only: {writer}");
        }
    }

    /// The directory is probed once per session and reused for later jobs.
    #[tokio::test]
    async fn log_dir_is_cached_per_session_and_follows_tmpdir() {
        let sid = test_session();
        let exec = mock(vec![
            ok("__FILAR_LOGDIR__=/var/run/app tmp/\n"),
            ok("__FILAR_PID__=1\n"),
            ok("__FILAR_PID__=2\n"),
        ]);
        start_job(&sid, "sleep 1", false, &exec).await.unwrap();
        start_job(&sid, "sleep 2", false, &exec).await.unwrap();
        let cmds = exec.commands.lock().unwrap().clone();
        assert_eq!(cmds.len(), 3, "second job must not probe again: {cmds:?}");
        assert!(cmds[1].contains(&format!("'/var/run/app tmp/filar-job-{sid}-job-1.log'")));
        assert!(cmds[2].contains(&format!("'/var/run/app tmp/filar-job-{sid}-job-2.log'")));
    }

    /// `reset_log_dir` (reconnect, pod change) makes the next job probe again.
    #[tokio::test]
    async fn reset_log_dir_forces_a_new_probe() {
        let sid = test_session();
        let exec = mock(vec![
            ok("__FILAR_LOGDIR__=/tmp\n"),
            ok("__FILAR_PID__=1\n"),
            ok("__FILAR_LOGDIR__=/dev/shm\n"),
            ok("__FILAR_PID__=2\n"),
        ]);
        start_job(&sid, "sleep 1", false, &exec).await.unwrap();
        reset_log_dir(&sid);
        start_job(&sid, "sleep 2", false, &exec).await.unwrap();
        let cmds = exec.commands.lock().unwrap().clone();
        assert_eq!(cmds[2], LOG_DIR_PROBE);
        assert!(cmds[3].contains(&format!("/dev/shm/filar-job-{sid}-job-2.log")));
    }

    #[tokio::test]
    async fn a_snapshot_tells_what_a_local_job_is_for_and_when_it_spoke() {
        let sid = test_session();
        let exec = MockExecutor {
            responses: StdMutex::new(vec![]),
            commands: StdMutex::new(vec![]),
        };
        // Quiet, then one line, then quiet until cancelled.
        #[cfg(unix)]
        let cmd = "sleep 0.5; echo hi; sleep 60";
        #[cfg(windows)]
        let cmd = "Start-Sleep -Milliseconds 500; 'hi'; Start-Sleep 60";
        start_job_explained(&sid, cmd, " Wait for the render ", true, &exec, None)
            .await
            .unwrap();
        let first = snapshot(&sid, 10).remove(0);
        assert_eq!(first.explanation, "Wait for the render");
        assert_eq!((first.times.last_output, first.times.finished), (None, None));
        let deadline = Instant::now() + SETTLE_DEADLINE;
        let spoke = loop {
            let snap = snapshot(&sid, 10).remove(0);
            if snap.times.last_output.is_some() && !snap.output_tail.is_empty() {
                break snap;
            }
            assert!(Instant::now() < deadline, "no output");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(spoke.times.last_output > Some(first.times.started));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(snapshot(&sid, 10).remove(0), spoke, "quiet: nothing changes");

        cancel_job(&sid, "job-1", true, &exec).await.unwrap();
        let ended = snapshot(&sid, 10).remove(0).times.finished;
        assert!(ended.is_some());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(snapshot(&sid, 10).remove(0).times.finished, ended, "frozen");
    }

    /// No writable candidate: an honest refusal, nothing is started or
    /// registered.
    #[tokio::test]
    async fn no_writable_dir_refuses_without_starting_a_job() {
        let sid = test_session();
        let exec = mock(vec![ok("")]);
        let err = start_job(&sid, "sleep 1", false, &exec).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("background job unavailable"), "{msg}");
        assert!(msg.contains("$TMPDIR, /tmp, /dev/shm"), "{msg}");
        assert!(msg.contains("run a short command directly"), "{msg}");
        assert_eq!(exec.commands.lock().unwrap().len(), 1, "only the probe ran");
        assert!(snapshot(&sid, 10).is_empty(), "no phantom job");
    }

    /// A failed redirect is a start error, not a job that "exited" silently:
    /// the probe runs once more, and a second failure gives up.
    #[tokio::test]
    async fn log_creation_failure_is_a_start_error() {
        let sid = test_session();
        let exec = mock(vec![
            ok("__FILAR_LOGDIR__=/tmp\n"),
            ok("__FILAR_LOG_FAILED__\n"),
            ok("__FILAR_LOGDIR__=/tmp\n"),
            ok("__FILAR_LOG_FAILED__\n"),
        ]);
        let err = start_job(&sid, "sleep 1", false, &exec).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("background job failed to start"), "{msg}");
        assert!(msg.contains("not writable"), "{msg}");
        let cmds = exec.commands.lock().unwrap().clone();
        assert_eq!(cmds.len(), 4, "{cmds:?}");
        assert!(cmds.iter().all(|c| !c.contains("nohup") || c.starts_with("if ( : >")));
        assert!(snapshot(&sid, 10).is_empty(), "no phantom job");
    }

    /// A stale cached directory (pod replaced, volume gone) recovers on the
    /// re-probe.
    #[tokio::test]
    async fn stale_cached_dir_recovers_after_reprobe() {
        let sid = test_session();
        let exec = mock(vec![
            ok("__FILAR_LOGDIR__=/tmp\n"),
            ok("__FILAR_LOG_FAILED__\n"),
            ok("__FILAR_LOGDIR__=/dev/shm\n"),
            ok("__FILAR_PID__=99\n"),
        ]);
        let out = start_job(&sid, "sleep 1", false, &exec).await.unwrap();
        assert!(out.contains("pid: 99"), "{out}");
        let cmds = exec.commands.lock().unwrap().clone();
        assert!(cmds[3].contains(&format!("/dev/shm/filar-job-{sid}-job-1.log")));
    }

    /// Cancelling removes the log in the chosen directory.
    #[tokio::test]
    async fn cancel_removes_the_log_in_the_chosen_dir() {
        let sid = test_session();
        let exec = mock(vec![ok("__FILAR_LOGDIR__=/dev/shm\n"), ok("__FILAR_PID__=5\n")]);
        start_job(&sid, "sleep 60", false, &exec).await.unwrap();
        cancel_job(&sid, "job-1", false, &exec).await.unwrap();
        let cmds = exec.commands.lock().unwrap().clone();
        let last = cmds.last().unwrap();
        assert_eq!(last, &format!("kill 5 2>/dev/null; rm -f /dev/shm/filar-job-{sid}-job-1.log"));
    }

    /// Markers are spliced into shell commands unquoted.
    #[test]
    fn markers_are_plain_shell_words() {
        for marker in [LOG_DIR_MARKER, PID_MARKER, LOG_FAILED_MARKER] {
            assert!(
                marker.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c == '='),
                "{marker} must need no shell quoting"
            );
        }
    }

    #[test]
    fn unexpected_start_output_is_an_error() {
        assert!(parse_remote_start("sh: nohup: not found\n").is_err());
        assert_eq!(parse_remote_start("noise\n__FILAR_PID__=12\n").unwrap(), RemoteStart::Started(12));
    }

    // --- #749: secrets in local background jobs -----------------------------

    /// How long a test waits for a local job to exit and its readers to
    /// finish (#783). `powershell` on a CI runner can take seconds to start,
    /// and the old 2 s budget made the Windows test flaky; a healthy job
    /// returns as soon as it settles, so the long budget only costs time
    /// when a job really hangs.
    const SETTLE_DEADLINE: Duration = Duration::from_secs(30);

    /// Wait for the session's first local job to exit and its readers to
    /// finish, up to [`SETTLE_DEADLINE`].
    async fn settled_snapshot(sid: &str) -> JobSnapshot {
        settled_snapshot_within(sid, SETTLE_DEADLINE).await
    }

    /// [`settled_snapshot`] with an explicit budget. Past it the test fails
    /// here, saying what the job was doing, rather than on a later
    /// assertion about its output.
    async fn settled_snapshot_within(sid: &str, budget: Duration) -> JobSnapshot {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let snap = snapshot(sid, 10)
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("session {sid} has no background job"));
            if snap.output_settled && snap.state != JobState::Running {
                return snap;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "background job did not settle within {budget:?}: state {:?}, \
                     output_settled {}, output so far: {:?}",
                    snap.state, snap.output_settled, snap.output_tail
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A job that does not settle fails in the helper with its state, not
    /// on the caller's assertion about the output (#783). The fixture is a
    /// remote job on the mock executor: nothing polls it, so it stays
    /// `Running` whatever the scheduler does — no real process could finish
    /// before the deadline is checked (review of #783).
    #[tokio::test]
    #[should_panic(expected = "background job did not settle within")]
    async fn settled_snapshot_reports_a_job_that_does_not_settle() {
        let sid = test_session();
        let exec = mock(vec![ok("__FILAR_LOGDIR__=/tmp\n"), ok("__FILAR_PID__=4242\n")]);
        start_job(&sid, "sleep 100", false, &exec).await.unwrap();
        settled_snapshot_within(&sid, Duration::from_millis(200)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_job_secret_reaches_child_env_and_output_is_masked() {
        let sid = test_session();
        let exec = mock(vec![]);
        let provider = filar_core::StaticSecretProvider::new();
        provider.insert("$FILAR_SECRET_1", "bg-secret-749");
        start_job_with_secrets(
            &sid,
            "printf '%s' \"$FILAR_SECRET_1\"",
            true,
            &exec,
            Some(&provider),
        )
        .await
        .unwrap();

        let snap = settled_snapshot(&sid).await;
        assert_eq!(snap.state, JobState::Done { exit_code: 0 });
        // The child expanded the variable from its environment; the value
        // is masked to the display marker in the UI snapshot.
        assert_eq!(snap.output_tail, "‹secret FILAR_SECRET_1›");

        let status = job_status(&sid, "job-1", 20, true, &exec).await.unwrap();
        assert!(status.contains("‹secret FILAR_SECRET_1›"), "{status}");
        assert!(!status.contains("bg-secret-749"), "secret leaked: {status}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_job_secret_reaches_powershell_variable_and_output_is_masked() {
        let sid = test_session();
        let exec = mock(vec![]);
        let provider = filar_core::StaticSecretProvider::new();
        provider.insert("$FILAR_SECRET_1", "bg-secret-749");
        start_job_with_secrets(
            &sid,
            "Write-Output $FILAR_SECRET_1",
            true,
            &exec,
            Some(&provider),
        )
        .await
        .unwrap();

        let snap = settled_snapshot(&sid).await;
        assert_eq!(snap.state, JobState::Done { exit_code: 0 });
        assert_eq!(snap.output_tail.trim(), "‹secret FILAR_SECRET_1›");

        let status = job_status(&sid, "job-1", 20, true, &exec).await.unwrap();
        assert!(!status.contains("bg-secret-749"), "secret leaked: {status}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_job_unreferenced_secret_is_not_injected() {
        let sid = test_session();
        let exec = mock(vec![]);
        let provider = filar_core::StaticSecretProvider::new();
        provider.insert("$FILAR_SECRET_1", "unused-bg");
        // The command probes the registered name itself, constructed at
        // runtime so the text never contains the whole word (which would
        // trigger detection). `unset` first isolates the check from any
        // inherited value; a launcher that injects every registered secret
        // would make printenv succeed and fail this test.
        start_job_with_secrets(
            &sid,
            "n=\"FILAR_SECRET_\"\"1\"; unset \"$n\"; printenv \"$n\"",
            true,
            &exec,
            Some(&provider),
        )
        .await
        .unwrap();
        let snap = settled_snapshot(&sid).await;
        assert_eq!(snap.state, JobState::Failed { exit_code: 1 });
        assert!(snap.output_tail.is_empty());
    }

    #[test]
    fn mask_job_secrets_replaces_values_with_markers() {
        let secrets = vec![
            ("FILAR_SECRET_10".to_string(), "long-value".to_string()),
            ("FILAR_SECRET_1".to_string(), "short".to_string()),
        ];
        let out = mask_job_secrets("long-value and short", &secrets);
        assert_eq!(out, "‹secret FILAR_SECRET_10› and ‹secret FILAR_SECRET_1›");
        // An unsubstituted literal placeholder is not a value — it stays.
        let out = mask_job_secrets("literal $FILAR_SECRET_1", &secrets);
        assert_eq!(out, "literal $FILAR_SECRET_1");
    }

    #[test]
    fn mask_job_secrets_resolves_overlapping_values() {
        // The shorter value is a prefix of the longer one: matching on the
        // original text must mask the full longer value, not leave its tail.
        let secrets = vec![
            ("FILAR_SECRET_10".to_string(), "prefix".to_string()),
            ("FILAR_SECRET_1".to_string(), "prefix-credential".to_string()),
        ];
        let out = mask_job_secrets("prefix-credential and prefix", &secrets);
        assert_eq!(out, "‹secret FILAR_SECRET_1› and ‹secret FILAR_SECRET_10›");
        // A match starting inside an earlier one is merged, not skipped:
        // no fragment of either value stays visible.
        let overlap = vec![
            ("FILAR_SECRET_1".to_string(), "abc".to_string()),
            ("FILAR_SECRET_2".to_string(), "bcdef".to_string()),
        ];
        assert_eq!(mask_job_secrets("abcdef", &overlap), "‹secret FILAR_SECRET_2›");
    }

    #[test]
    fn mask_job_secrets_never_rescans_placeholders() {
        // A value equal to another secret's placeholder text: the inserted
        // marker must not be masked a second time.
        let secrets = vec![
            ("FILAR_SECRET_1".to_string(), "abc".to_string()),
            (
                "FILAR_SECRET_2".to_string(),
                "$FILAR_SECRET_1".to_string(),
            ),
        ];
        assert_eq!(mask_job_secrets("abc", &secrets), "‹secret FILAR_SECRET_1›");
    }

    #[tokio::test]
    async fn a_marker_in_a_job_command_is_rejected_before_it_starts() {
        // #750: the model copied the display marker into a background job —
        // nothing may start, and the error explains the marker.
        let sid = test_session();
        let exec = mock(vec![]);
        let err = start_job_with_secrets(
            &sid,
            "printf '%s' '‹secret FILAR_SECRET_1›' > f",
            true,
            &exec,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("masked-secret marker"), "{err}");
        assert!(snapshot(&sid, 10).is_empty(), "no job may be registered");
    }

    #[test]
    fn powershell_job_script_keeps_values_out_of_the_command_line() {
        // The value reaches the child via Command::env only: a process
        // observer reading the -Command line must not see it, whatever
        // characters it contains (#749 review).
        let value = "x\u{2019}; Write-Output INJECTED; #";
        let secrets = vec![("FILAR_SECRET_1".to_string(), value.to_string())];
        let script = powershell_job_script("Write-Output $FILAR_SECRET_1", &secrets);
        assert!(
            script.contains("$FILAR_SECRET_1 = $env:FILAR_SECRET_1"),
            "{script}"
        );
        assert!(!script.contains(value), "value on the command line: {script}");
    }

    #[test]
    fn withheld_suffix_len_finds_incomplete_prefixes() {
        let secrets = vec![("FILAR_SECRET_1".to_string(), "prefix-credential".to_string())];
        assert_eq!(withheld_suffix_len("hello pre", &secrets), 3);
        assert_eq!(withheld_suffix_len("hello prefix-credentia", &secrets), 16);
        // A complete value is masked, not withheld; unrelated text holds nothing.
        assert_eq!(withheld_suffix_len("hello prefix-credential", &secrets), 0);
        assert_eq!(withheld_suffix_len("hello", &secrets), 0);
        assert_eq!(withheld_suffix_len("", &secrets), 0);
        assert_eq!(withheld_suffix_len("hello pre", &[]), 0);
    }

    #[test]
    fn live_output_withholds_incomplete_secret_prefix_until_eof() {
        let record = JobRecord {
            explanation: String::new(),
            times: JobTimes::starting_now(),
            output_clock: None,
            command: "job".to_string(),
            pid: None,
            state: JobState::Running,
            output: String::new(),
            polled_lines: 0,
            polled_whole: false,
            log_path: None,
            local_child: None,
            output_buf: Some(Arc::new(Mutex::new("hello pre".to_string()))),
            readers_open: Some(Arc::new(AtomicUsize::new(1))),
            secrets: vec![("FILAR_SECRET_1".to_string(), "prefix-credential".to_string())],
        };
        // Readers still open: the trailing fragment could grow into the
        // secret — neither the snapshot nor the tail may show it.
        assert_eq!(local_output_snapshot(&record), "hello ");
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "hello ");
        // A complete value is masked even while output is growing.
        *record.output_buf.as_ref().unwrap().lock().unwrap() =
            "hello prefix-credential".to_string();
        assert_eq!(
            local_output_tail(&record, 10, readers_still_open(&record)),
            "hello ‹secret FILAR_SECRET_1›"
        );
        // EOF: the fragment can never complete — it is shown as-is.
        *record.output_buf.as_ref().unwrap().lock().unwrap() = "hello pre".to_string();
        record
            .readers_open
            .as_ref()
            .unwrap()
            .store(0, AtomicOrdering::Release);
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "hello pre");
        assert_eq!(local_output_snapshot(&record), "hello pre");
    }

    #[test]
    fn live_holdback_never_splits_a_complete_self_overlapping_match() {
        // Regression: value `abab`, live output `abab` — the trailing `ab`
        // is a proper prefix of the value, but the output is a COMPLETE
        // match and must be masked whole, not cut down to a leaked `ab`.
        let record = JobRecord {
            explanation: String::new(),
            times: JobTimes::starting_now(),
            output_clock: None,
            command: "job".to_string(),
            pid: None,
            state: JobState::Running,
            output: String::new(),
            polled_lines: 0,
            polled_whole: false,
            log_path: None,
            local_child: None,
            output_buf: Some(Arc::new(Mutex::new("abab".to_string()))),
            readers_open: Some(Arc::new(AtomicUsize::new(1))),
            secrets: vec![("FILAR_SECRET_1".to_string(), "abab".to_string())],
        };
        assert_eq!(local_output_snapshot(&record), "‹secret FILAR_SECRET_1›");
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "‹secret FILAR_SECRET_1›");
        // Self-overlapping occurrences merge into one masked span.
        *record.output_buf.as_ref().unwrap().lock().unwrap() = "ababab".to_string();
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "‹secret FILAR_SECRET_1›");
        // An incomplete trailing fragment is still withheld while growing.
        record
            .readers_open
            .as_ref()
            .unwrap()
            .store(1, AtomicOrdering::Release);
        *record.output_buf.as_ref().unwrap().lock().unwrap() = "xab".to_string();
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "x");
    }

    #[test]
    fn live_holdback_protects_prefix_starting_inside_a_complete_match() {
        // Regression: value `ABCXYZABC`, live output `ABCXYZABCXYZ` — the
        // incomplete second occurrence starts inside the complete match.
        // The match is shown whole (masked); the trailing `XYZ` is withheld.
        let mut record = JobRecord {
            explanation: String::new(),
            times: JobTimes::starting_now(),
            output_clock: None,
            command: "job".to_string(),
            pid: None,
            state: JobState::Running,
            output: String::new(),
            polled_lines: 0,
            polled_whole: false,
            log_path: None,
            local_child: None,
            output_buf: Some(Arc::new(Mutex::new("ABCXYZABCXYZ".to_string()))),
            readers_open: Some(Arc::new(AtomicUsize::new(1))),
            secrets: vec![("FILAR_SECRET_1".to_string(), "ABCXYZABC".to_string())],
        };
        assert_eq!(local_output_snapshot(&record), "‹secret FILAR_SECRET_1›");
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "‹secret FILAR_SECRET_1›");
        // EOF releases the fragment (it can never complete) and masks.
        record
            .readers_open
            .as_ref()
            .unwrap()
            .store(0, AtomicOrdering::Release);
        assert_eq!(
            local_output_tail(&record, 10, readers_still_open(&record)),
            "‹secret FILAR_SECRET_1›XYZ"
        );

        // Two values, the second's incomplete prefix starts inside the
        // first's complete match: `abc` + `bcdef`, live buffer `abcde`.
        record.secrets = vec![
            ("FILAR_SECRET_1".to_string(), "abc".to_string()),
            ("FILAR_SECRET_2".to_string(), "bcdef".to_string()),
        ];
        *record.output_buf.as_ref().unwrap().lock().unwrap() = "abcde".to_string();
        record
            .readers_open
            .as_ref()
            .unwrap()
            .store(1, AtomicOrdering::Release);
        assert_eq!(local_output_snapshot(&record), "‹secret FILAR_SECRET_1›");
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "‹secret FILAR_SECRET_1›");
        // The final `f` arrives: the merged complete match masks whole.
        *record.output_buf.as_ref().unwrap().lock().unwrap() = "abcdef".to_string();
        assert_eq!(local_output_tail(&record, 10, readers_still_open(&record)), "‹secret FILAR_SECRET_2›");
    }
}
