//! WinRM executor (#708): `CommandExecutor` over WSMan/PSRP for Windows
//! targets, behind the `winrm` feature.
//!
//! The public [`CommandExecutor`] trait is unchanged — the agent layer never
//! learns about WinRM. One [`WinrmExecutor`] owns one persistent WinRM shell
//! carrying one PSRP runspace pool (`MinRunspaces = MaxRunspaces = 1`) — the
//! pool is seeded through the Create `creationXml`, no separate carrier
//! command exists. Exactly one pipeline runs at a time.
//!
//! Cancellation state lives in one small mutex ([`RunPhase`]): every
//! transition (dispatch starts, command id known, run ends) and every cancel
//! request happen under it, so a cancel is either parked for the dispatch in
//! progress or turned into a WSMan Signal for the known command — never lost,
//! and never left over for the next command. [`cancel`](CommandExecutor::cancel)
//! does not wait for the Signal and never touches the execution or session
//! mutexes. A run whose future is dropped mid-flight signals its command and
//! retires the session, because an abandoned request may leave the sealed
//! session out of step with the server.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use base64::Engine;
use filar_core::{CoreError, Result, SecretProvider, WinrmTarget, WinrmTransport};
use tokio::sync::{mpsc, OwnedMutexGuard};
use tracing::warn;
use uuid::Uuid;

use crate::{CommandExecutor, CommandResult, StreamEvent};

use self::auth::AuthSession;
use self::client::{DispatchError, Session, WsmanClient};
use self::protocol::Defragmenter;

pub(crate) mod auth;
pub(crate) mod client;
pub(crate) mod protocol;
#[cfg(test)]
mod mock_tests;

/// Executes commands on a Windows host over WinRM (WSMan/PSRP).
///
/// The shell and runspace pool are opened lazily on the first command and
/// persist across commands; [`close`](Self::close) tears them down. The
/// executor is cheap to clone; all clones share the same session.
#[derive(Clone)]
pub struct WinrmExecutor {
    inner: Arc<Inner>,
}

struct Inner {
    target: WinrmTarget,
    secrets: Arc<dyn SecretProvider>,
    /// Current open session, if any.
    session: tokio::sync::Mutex<Option<Session>>,
    /// Held for the duration of one command: only one pipeline at a time.
    execution: Arc<tokio::sync::Mutex<()>>,
    /// Phase of the current run, for cancellation. Held only for short,
    /// non-async sections; never while awaiting.
    phase: StdMutex<RunPhase>,
    /// Source of per-run ids, so a guard only ever clears its own run.
    next_run: AtomicU64,
    /// Last known working directory, tracked from the status record.
    cwd: StdMutex<Option<String>>,
}

/// Where the current run is, as seen by [`cancel`](CommandExecutor::cancel).
enum RunPhase {
    /// No command in flight: a cancel is a no-op.
    Idle,
    /// Session setup or Command/Send in flight; the command id is unknown.
    /// A cancel is parked here and acted on as soon as the id is known.
    Dispatching { run: u64, cancel_requested: bool },
    /// The command runs remotely under a known id: a cancel signals it.
    Active { run: u64, command: ActiveCommand },
}

impl RunPhase {
    fn run(&self) -> Option<u64> {
        match self {
            RunPhase::Idle => None,
            RunPhase::Dispatching { run, .. } | RunPhase::Active { run, .. } => Some(*run),
        }
    }
}

/// Cancellation-safe snapshot of the running command. Clone before
/// signalling: none of these fields borrow the execution permit or the
/// session mutex.
#[derive(Clone)]
struct ActiveCommand {
    client: Arc<WsmanClient>,
    shell_id: String,
    /// Server-assigned WSMan command id of the running pipeline.
    command_id: Uuid,
    cancelled: Arc<AtomicBool>,
}

impl ActiveCommand {
    /// Mark cancelled and send the Signal in the background, once.
    fn signal_once(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            spawn_signal(self.client.clone(), self.shell_id.clone(), self.command_id);
        }
    }
}

/// Fire a best-effort Signal without making the caller wait for it (on a
/// sealed session it queues behind the in-flight Receive).
fn spawn_signal(client: Arc<WsmanClient>, shell_id: String, command_id: Uuid) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        if let Err(error) = client.signal_for(&shell_id, command_id).await {
            warn!(target: "filar_transport::winrm", %error, "WinRM Signal failed");
        }
    });
}

/// Mark a session unusable and delete its shell in the background. Deleting
/// the shell also stops any pipeline still running in it.
fn retire_session(session: &Session) {
    if session.retired.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let client = session.client.clone();
    let shell_id = session.shell_id.clone();
    runtime.spawn(async move {
        if let Err(error) = client.delete_shell(&shell_id).await {
            warn!(target: "filar_transport::winrm", %error, "WinRM shell cleanup failed");
        }
    });
}

/// Owns one run's registration in [`RunPhase`]. Dropping it returns the
/// phase to `Idle` (clearing any parked cancel). If the run did not finish —
/// its future was dropped mid-flight — the command is signalled and the
/// session retired.
struct RunGuard<'a> {
    inner: &'a Inner,
    run: u64,
    session: Option<Session>,
    finished: bool,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        let previous = {
            let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
            if phase.run() != Some(self.run) {
                return;
            }
            std::mem::replace(&mut *phase, RunPhase::Idle)
        };
        if self.finished {
            return;
        }
        if let RunPhase::Active { command, .. } = previous {
            command.signal_once();
        }
        if let Some(session) = self.session.as_ref() {
            retire_session(session);
        }
    }
}

impl WinrmExecutor {
    /// Build an executor for a validated target. The password is resolved
    /// per command from `secrets` according to
    /// [`password_source`](WinrmTarget::password_source); it never passes
    /// through this struct's API.
    pub fn new(target: WinrmTarget, secrets: Arc<dyn SecretProvider>) -> Result<Self> {
        target.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                target,
                secrets,
                session: tokio::sync::Mutex::new(None),
                execution: Arc::new(tokio::sync::Mutex::new(())),
                phase: StdMutex::new(RunPhase::Idle),
                next_run: AtomicU64::new(1),
                cwd: StdMutex::new(None),
            }),
        })
    }

    /// Close the persistent shell and runspace pool. Subsequent commands
    /// reopen a fresh session. Errors while deleting the shell are returned
    /// but the local session handle is dropped either way.
    pub async fn close(&self) -> Result<()> {
        let _permit = self.reserve()?;
        let session = self.inner.session.lock().await.take();
        // A retired session's shell is already being deleted in the background.
        if let Some(session) = session.filter(|session| !session.is_retired()) {
            session.client.delete(&session).await?;
        }
        Ok(())
    }

    fn reserve(&self) -> Result<OwnedMutexGuard<()>> {
        self.inner
            .execution
            .clone()
            .try_lock_owned()
            .map_err(|_| CoreError::Other("a WinRM command is already running on this target".into()))
    }

    /// Resolve the password from the configured source. The value is
    /// zeroized when the last reference drops.
    fn resolve_password(&self) -> Result<zeroize::Zeroizing<String>> {
        let target = &self.inner.target;
        let name = match target.password_source {
            filar_core::WinrmPasswordSource::Env => "WINRM_PASSWORD".to_string(),
            filar_core::WinrmPasswordSource::Keyring
            | filar_core::WinrmPasswordSource::SecretProvider => {
                format!("winrm_target:{}", target.name)
            }
        };
        let password = self.inner.secrets.get(&name).map_err(|error| match error {
            CoreError::Secret(message) => CoreError::Secret(format!(
                "WinRM password for target \"{}\": {message}",
                target.name
            )),
            other => other,
        })?;
        Ok(zeroize::Zeroizing::new(password))
    }

    /// Build a fresh HTTP/SSPI client for this target.
    async fn connect_client(&self) -> Result<Arc<WsmanClient>> {
        let target = &self.inner.target;
        let password = self.resolve_password()?;
        let tls = target.transport == WinrmTransport::Https;
        let auth = AuthSession::new(target.auth, &target.username, password, &target.host, tls)?;
        let timeout = Duration::from_secs(target.timeout_secs);
        Ok(Arc::new(
            WsmanClient::new(
                &target.host,
                target.port,
                tls,
                target.ca_file.as_deref(),
                auth,
                timeout,
            )
            .await?,
        ))
    }

    /// Open a session, reconnecting once if the connection dies before any
    /// command was dispatched. Failures after dispatch are the caller's
    /// problem: the command may already be running remotely, so the error
    /// is reported as indeterminate and never auto-retried.
    async fn ensure_session(&self) -> Result<Session> {
        let mut guard = self.inner.session.lock().await;
        if let Some(session) = guard.as_ref() {
            if !session.is_retired() {
                return Ok(session.clone());
            }
            *guard = None;
        }
        let client = self.connect_client().await?;
        let session = match client.open().await {
            Ok(session) => session,
            Err(error) if crate::error::is_connection_lost(&error) => {
                warn!(
                    target: "filar_transport::winrm",
                    target_name = %self.inner.target.name,
                    "WinRM connection failed before dispatch; reconnecting once"
                );
                let reconnect = self.connect_client().await?;
                reconnect.open().await.map_err(|retry| {
                    CoreError::ConnectionLost(format!(
                        "WinRM reconnect failed before command dispatch: {retry}"
                    ))
                })?
            }
            Err(error) => return Err(error),
        };
        *guard = Some(session.clone());
        Ok(session)
    }

    /// Cancel whatever the current run is doing; see [`RunPhase`].
    fn request_cancel(&self) {
        let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
        match &mut *phase {
            RunPhase::Idle => {}
            RunPhase::Dispatching { cancel_requested, .. } => *cancel_requested = true,
            RunPhase::Active { command, .. } => command.signal_once(),
        }
    }

    /// PowerShell single-quoted literal: `'` → `''`.
    fn powershell_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    /// Build the invocation script: run the user command via
    /// `Invoke-Expression`, snapshot `$?` / `$LASTEXITCODE` / the FileSystem
    /// cwd, and emit a unique-marker status record we can strip from stdout.
    ///
    /// A bare `exit N` would tear down the pipeline before the record is
    /// written; the exit code path via `$LASTEXITCODE` does not rely on it.
    fn invocation_script(command: &str, restore: Option<&str>, marker: &str) -> String {
        let command = Self::powershell_literal(&format!("{}{}", restore.unwrap_or(""), command));
        let marker_literal = Self::powershell_literal(marker);
        format!(
            "$global:LASTEXITCODE = 0; try {{ Invoke-Expression -Command {command}; $__filar_ok = $? }} catch {{ $__filar_ok = $false; Write-Error -ErrorRecord $_ }}; if ($__filar_ok) {{ $__filar_exit = [int]$LASTEXITCODE }} elseif ($null -ne $LASTEXITCODE -and [int]$LASTEXITCODE -ne 0) {{ $__filar_exit = [int]$LASTEXITCODE }} else {{ $__filar_exit = 1 }}; $__filar_cwd = (Get-Location -PSProvider FileSystem).ProviderPath; $__filar_status = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes(\"$__filar_ok|$__filar_exit|$__filar_cwd\")); Write-Output ({marker_literal} + $__filar_status + '__END__')"
        )
    }

    /// `Set-Location` prefix restoring the tracked cwd for the next command.
    fn cwd_restore(&self) -> Option<String> {
        let cwd = self
            .inner
            .cwd
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        Some(format!(
            "Set-Location -LiteralPath {}; ",
            Self::powershell_literal(&cwd)
        ))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.inner.target.timeout_secs)
    }

    /// Run one pipeline and collect its result. Shared by
    /// [`run`](Self::run) and the streaming receiver.
    async fn drive_pipeline(
        &self,
        command: &str,
        events: Option<mpsc::Sender<StreamEvent>>,
    ) -> Result<CommandResult> {
        let run = self.inner.next_run.fetch_add(1, Ordering::SeqCst);
        {
            let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
            *phase = RunPhase::Dispatching {
                run,
                cancel_requested: false,
            };
        }
        let mut guard = RunGuard {
            inner: &self.inner,
            run,
            session: None,
            finished: false,
        };
        let result = self.drive_registered(command, events, &mut guard).await;
        guard.finished = true;
        result
    }

    /// Body of [`drive_pipeline`](Self::drive_pipeline) once the run is
    /// registered in [`RunPhase`].
    async fn drive_registered(
        &self,
        command: &str,
        events: Option<mpsc::Sender<StreamEvent>>,
        guard: &mut RunGuard<'_>,
    ) -> Result<CommandResult> {
        let run = guard.run;
        let session = self.ensure_session().await?;
        guard.session = Some(session.clone());
        let client = session.client.clone();

        let marker = format!("__FILAR_{}__", Uuid::new_v4());
        let script = Self::invocation_script(command, self.cwd_restore().as_deref(), &marker);
        let pid = Uuid::new_v4();
        let timeout = self.timeout();
        // The command budget covers dispatch too: Command and the
        // continuation Sends are bounded by the same deadline as Receive.
        let started = Instant::now();
        let deadline = started + timeout;

        // CREATE_PIPELINE goes to the wire as a CommandLine (first fragment
        // in Arguments); no END_OF_PIPELINE_INPUT is sent because the
        // pipeline is created with NoInput = true (pypsrp `invoke`).
        let create = protocol::psrp_message(
            protocol::MT_CREATE_PIPELINE,
            session.rpid,
            pid,
            &protocol::create_pipeline_payload(&script, &session.protocol_version),
        );
        if self.take_parked_cancel(run) {
            return Err(CoreError::Other("WinRM command was cancelled before dispatch".into()));
        }
        let command_id = match client.start_pipeline(&session, pid, create, deadline).await {
            Ok(command_id) => command_id,
            Err(DispatchError { error, command_id }) => {
                return Err(self.after_dispatch_error(error, &session, command_id.is_some()));
            }
        };

        let active = ActiveCommand {
            client: client.clone(),
            shell_id: session.shell_id.clone(),
            command_id,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        // Publish the command id and look at a parked cancel in one step: a
        // cancel either landed before (parked, handled here) or lands after
        // (sees `Active` and signals) — there is no window in between.
        let cancelled_during_dispatch = {
            let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
            let parked = matches!(
                &*phase,
                RunPhase::Dispatching { run: current, cancel_requested: true } if *current == run
            );
            *phase = RunPhase::Active {
                run,
                command: active.clone(),
            };
            parked
        };
        if cancelled_during_dispatch {
            active.signal_once();
            return Err(CoreError::Other("WinRM command was cancelled during dispatch".into()));
        }

        let mut defragmenter = Defragmenter::new();
        let mut filter = StatusFilter::new(marker);
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut last_exit: Option<i32> = None;
        let mut failure: Option<String> = None;

        loop {
            if active.cancelled.load(Ordering::SeqCst) {
                return Err(CoreError::Other("WinRM command was cancelled".into()));
            }
            if Instant::now() >= deadline {
                active.signal_once();
                return Err(CoreError::Other(format!(
                    "WinRM command timed out after {}s",
                    timeout.as_secs()
                )));
            }
            // Each Receive waits server-side at most until the deadline (see
            // `client::receive_wait`), so a terminal reply in hand was
            // produced within the budget.
            let mut data = match client
                .receive(&session, &mut defragmenter, command_id, pid, deadline)
                .await
            {
                Ok(data) => data,
                Err(error) => return Err(self.after_dispatch_error(error, &session, true)),
            };
            if let Some(exit) = data.exit_code.take() {
                last_exit = Some(exit);
            }
            if let Some(text) = data.failure.take() {
                failure = Some(text);
            }
            let stdout_values = std::mem::take(&mut data.stdout);
            for value in stdout_values {
                let cleaned = filter.feed(&value);
                Self::emit(&events, &cleaned, false, &active).await?;
                stdout.push_str(&cleaned);
            }
            let stderr_values = std::mem::take(&mut data.stderr);
            for value in stderr_values {
                let text = ensure_newline(&value);
                Self::emit(&events, &text, true, &active).await?;
                stderr.push_str(&text);
            }
            if data.is_terminal() {
                break;
            }
        }

        let remaining = filter.finish();
        if !remaining.is_empty() {
            Self::emit(&events, &remaining, false, &active).await?;
            stdout.push_str(&remaining);
        }

        // A terminal state can arrive in the same Receive batch that the
        // cancel flag was set in; a cancelled run must never report `Ok`
        // with partial output.
        if active.cancelled.load(Ordering::SeqCst) {
            return Err(CoreError::Other("WinRM command was cancelled".into()));
        }

        if let Some(failure) = failure {
            return Err(CoreError::Other(format!(
                "WinRM pipeline failed: {failure}; stderr: {}",
                snippet(&stderr)
            )));
        }

        let status = filter.status();
        let exit_code = status.as_ref().map(|s| s.exit).or(last_exit);
        if let Some(status) = status {
            if !status.cwd.is_empty() {
                let mut cwd = self.inner.cwd.lock().unwrap_or_else(|p| p.into_inner());
                *cwd = Some(status.cwd);
            }
        }
        Ok(CommandResult {
            stdout,
            stderr,
            exit_code,
            duration: started.elapsed(),
            cwd: self
                .inner
                .cwd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        })
    }

    /// Consume a cancel parked for `run` while it is still dispatching.
    fn take_parked_cancel(&self, run: u64) -> bool {
        let mut phase = self.inner.phase.lock().unwrap_or_else(|p| p.into_inner());
        match &mut *phase {
            RunPhase::Dispatching {
                run: current,
                cancel_requested,
            } if *current == run => std::mem::take(cancel_requested),
            _ => false,
        }
    }

    /// Errors once Command may have reached the server must never look
    /// retryable: the command may be running (or have run) remotely. The
    /// session is retired — its shell deleted best-effort, which also stops
    /// a dangling pipeline — so the next command opens a fresh one, and the
    /// outcome is reported as indeterminate. A credential rejection keeps
    /// its type so callers can tell it apart.
    fn after_dispatch_error(&self, error: CoreError, session: &Session, dispatched: bool) -> CoreError {
        retire_session(session);
        if matches!(error, CoreError::AccessDenied(_)) {
            return error;
        }
        let stage = if dispatched {
            "after command dispatch"
        } else {
            "during command dispatch"
        };
        if crate::error::is_connection_lost(&error) {
            CoreError::Other(format!(
                "WinRM connection lost {stage}; result is indeterminate: {error}"
            ))
        } else {
            CoreError::Other(format!(
                "WinRM request failed {stage}; result is indeterminate: {error}"
            ))
        }
    }

    async fn emit(
        events: &Option<mpsc::Sender<StreamEvent>>,
        chunk: &str,
        is_stderr: bool,
        active: &ActiveCommand,
    ) -> Result<()> {
        let Some(events) = events else {
            return Ok(());
        };
        if chunk.is_empty() {
            return Ok(());
        }
        let event = if is_stderr {
            StreamEvent::Stderr(chunk.to_string())
        } else {
            StreamEvent::Stdout(chunk.to_string())
        };
        if events.send(event).await.is_err() {
            // The streaming receiver was dropped: stop the pipeline instead
            // of leaving it running on the target.
            active.signal_once();
            return Err(CoreError::Other(
                "WinRM streaming receiver was dropped; command cancelled".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl CommandExecutor for WinrmExecutor {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        let _permit = self.reserve()?;
        self.drive_pipeline(command, None).await
    }

    async fn run_streaming(&self, command: &str) -> Result<mpsc::Receiver<StreamEvent>> {
        // The permit moves into the streaming task: a streaming command
        // occupies the executor exactly like `run` does.
        let permit = self.reserve()?;
        let (tx, rx) = mpsc::channel(64);
        let exec = self.clone();
        let command = command.to_string();
        tokio::spawn(async move {
            let _permit = permit;
            let result = exec.drive_pipeline(&command, Some(tx.clone())).await;
            let exit = result.ok().and_then(|r| r.exit_code);
            // Best effort: the receiver may be gone, which simply means the
            // consumer does not care about the final event.
            let _ = tx.send(StreamEvent::Exit(exit)).await;
        });
        Ok(rx)
    }

    async fn cancel(&self) -> Result<()> {
        self.request_cancel();
        Ok(())
    }

    async fn set_cwd(&self, path: &str) -> Result<()> {
        if !crate::is_safe_cwd(path) {
            return Err(CoreError::Other("invalid cwd".into()));
        }
        let mut cwd = self.inner.cwd.lock().unwrap_or_else(|p| p.into_inner());
        *cwd = Some(path.trim().to_string());
        Ok(())
    }

    async fn current_cwd(&self) -> Option<String> {
        self.inner
            .cwd
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

fn ensure_newline(value: &str) -> String {
    if value.ends_with('\n') {
        value.to_string()
    } else {
        format!("{value}\n")
    }
}

fn snippet(text: &str) -> String {
    const MAX: usize = 4 * 1024;
    let mut out: String = text.chars().take(MAX).collect();
    if text.len() > MAX {
        out.push('…');
    }
    out
}

/// Parsed `success|exit|cwd` status record (`cwd` keeps any `|` in it).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandStatus {
    ok: bool,
    exit: i32,
    cwd: String,
}

fn parse_status(text: &str) -> CommandStatus {
    let mut parts = text.split('|');
    let ok = parts.next() == Some("True");
    let parsed = parts.next().and_then(|value| value.parse::<i32>().ok());
    // A failed invocation reporting exit 0 (e.g. `$?` false with a native
    // command that returned 0) is still a failure.
    let exit = match parsed {
        Some(code) if code != 0 || ok => code,
        _ => 1,
    };
    let cwd = parts.collect::<Vec<_>>().join("|");
    CommandStatus { ok, exit, cwd }
}

/// Removes the unique-marker status record from stdout. The record is one
/// `Write-Output` line; both it and ordinary output can be split across
/// PSRP messages at arbitrary byte boundaries, so buffering is line-based.
struct StatusFilter {
    marker: String,
    partial: String,
    status: Option<CommandStatus>,
}

impl StatusFilter {
    fn new(marker: String) -> Self {
        Self {
            marker,
            partial: String::new(),
            status: None,
        }
    }

    /// Feed one output value; returns the cleaned text (without the status
    /// record) to forward.
    fn feed(&mut self, chunk: &str) -> String {
        self.partial.push_str(chunk);
        let mut out = String::new();
        while let Some(position) = self.partial.find('\n') {
            let line = self.partial[..position].to_string();
            self.partial.drain(..=position);
            self.handle_line(&line, &mut out);
        }
        if self.partial.starts_with(&self.marker) {
            // The status record is a single Write-Output line without a
            // trailing newline; once its terminator is buffered it is
            // complete even without '\n'.
            if let Some(end) = self.partial.find("__END__") {
                let line: String = self.partial.drain(..end + "__END__".len()).collect();
                self.handle_line(&line, &mut out);
            }
        } else if !self.partial.is_empty() && !self.can_become_marker(&self.partial) {
            // Ordinary unterminated text can never be the record (the
            // record always starts with the unique marker): forward it so
            // streaming consumers see output immediately.
            out.push_str(&self.partial);
            self.partial.clear();
        }
        out
    }

    /// Flush at end of stream: the final line carries no newline.
    fn finish(&mut self) -> String {
        if self.partial.is_empty() {
            return String::new();
        }
        let line = std::mem::take(&mut self.partial);
        let mut out = String::new();
        self.handle_line(&line, &mut out);
        out
    }

    fn status(&self) -> Option<CommandStatus> {
        self.status.clone()
    }

    fn can_become_marker(&self, value: &str) -> bool {
        !value.is_empty() && value.len() <= self.marker.len() && self.marker.starts_with(value)
    }

    /// Handle one logical line (without the trailing newline, without the
    /// `__END__` terminator when it arrived unterminated).
    fn handle_line(&mut self, line: &str, out: &mut String) {
        if let Some(rest) = line.strip_prefix(&self.marker) {
            if let Some(end) = rest.find("__END__") {
                let encoded = &rest[..end];
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
                    if let Ok(text) = String::from_utf8(bytes) {
                        self.status = Some(parse_status(&text));
                    }
                }
                let tail = &rest[end + "__END__".len()..];
                if !tail.is_empty() {
                    out.push_str(tail);
                    out.push('\n');
                }
                return;
            }
            // Marker without its terminator: corrupt record, drop the line
            // rather than leaking it into stdout.
            return;
        }
        // No `can_become_marker` branch here: a '\n'-terminated line is a
        // complete output line, and the status record never contains '\n',
        // so such a line cannot be a fragment of the record — it is
        // ordinary output (marker fragments without their terminator are
        // handled by feed's partial-buffer logic, which never sees '\n').
        out.push_str(line);
        out.push('\n');
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_literal_escapes_single_quotes() {
        assert_eq!(WinrmExecutor::powershell_literal("a'b"), "'a''b'");
        assert_eq!(WinrmExecutor::powershell_literal("C:\\dir"), "'C:\\dir'");
    }

    #[test]
    fn invocation_script_wraps_and_restores() {
        let script = WinrmExecutor::invocation_script(
            "Get-Item .",
            Some("Set-Location -LiteralPath 'C:\\x'; "),
            "__FILAR_test__",
        );
        assert!(script.contains("Invoke-Expression -Command 'Set-Location -LiteralPath ''C:\\x''; Get-Item .'"), "{script}");
        assert!(script.contains("__FILAR_test__"), "{script}");
        assert!(script.contains("__END__"), "{script}");
    }

    #[test]
    fn status_filter_strips_record_and_splits_marker() {
        let mut filter = StatusFilter::new("__FILAR_m__".to_string());
        let record = format!(
            "__FILAR_m__{}__END__",
            base64::engine::general_purpose::STANDARD.encode("True|0|C:\\dir")
        );
        // Marker split across two chunks at an arbitrary byte boundary.
        let split_at = 4;
        let first = filter.feed(&record[..split_at]);
        assert!(first.is_empty());
        let rest = filter.feed(&record[split_at..]);
        assert!(rest.is_empty());
        let done = filter.finish();
        assert!(done.is_empty());
        let status = filter.status().expect("status record parsed");
        assert!(status.ok);
        assert_eq!(status.exit, 0);
        assert_eq!(status.cwd, "C:\\dir");
    }

    #[test]
    fn status_filter_forwards_line_terminated_marker_prefix_as_output() {
        // A '\n'-terminated line that merely prefixes the marker is
        // ordinary output: the status record never contains '\n', so such a
        // line cannot be a fragment of it (review round 2).
        let mut filter = StatusFilter::new("__FILAR_m__".to_string());
        let out = filter.feed("__FI\n");
        assert_eq!(out, "__FI\n");
        assert!(filter.status().is_none());
    }

    #[test]
    fn status_filter_keeps_cwd_with_pipe() {
        let mut filter = StatusFilter::new("__FILAR_m__".to_string());
        let record = format!(
            "__FILAR_m__{}__END__",
            base64::engine::general_purpose::STANDARD.encode("True|0|C:\\a|b")
        );
        filter.feed(&record);
        let status = filter.status().expect("status record parsed");
        assert_eq!(status.cwd, "C:\\a|b");
    }

    #[test]
    fn false_status_with_zero_exit_becomes_one() {
        let status = parse_status("False|0|C:\\");
        assert!(!status.ok);
        assert_eq!(status.exit, 1);
    }

    #[test]
    fn status_filter_forwards_regular_output() {
        let mut filter = StatusFilter::new("__FILAR_m__".to_string());
        let mut out = String::new();
        out.push_str(&filter.feed("hello"));
        out.push_str(&filter.feed(" world\nline two"));
        out.push_str(&filter.feed("\n"));
        assert_eq!(out, "hello world\nline two\n");
    }
}
