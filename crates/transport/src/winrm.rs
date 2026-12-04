//! WinRM executor (#708): `CommandExecutor` over WSMan/PSRP for Windows
//! targets, behind the `winrm` feature.
//!
//! The public [`CommandExecutor`] trait is unchanged — the agent layer never
//! learns about WinRM. One [`WinrmExecutor`] owns one persistent WinRM shell
//! carrying one PSRP runspace pool (`MinRunspaces = MaxRunspaces = 1`) — the
//! pool is seeded through the Create `creationXml`, no separate carrier
//! command exists. Exactly one pipeline runs at a time;
//! [`cancel`](CommandExecutor::cancel) sends an independent WSMan Signal that
//! never queues behind a running Receive, and never touches the execution or
//! session mutexes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use base64::Engine;
use filar_core::{CoreError, Result, SecretProvider, WinrmTarget, WinrmTransport};
use tokio::sync::{mpsc, OwnedMutexGuard};
use tracing::warn;
use uuid::Uuid;

use crate::{CommandExecutor, CommandResult, StreamEvent};

use self::auth::AuthSession;
use self::client::{Session, WsmanClient};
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
    /// Snapshot of the in-flight command for cancellation. Never taken
    /// while the execution permit is held: cancel works without it.
    active: StdMutex<Option<ActiveCommand>>,
    /// True only between the start of `drive_pipeline` and the registration
    /// of the active command: a cancel that finds no `active` in this
    /// window parks here instead of being lost.
    dispatching: AtomicBool,
    /// Cancel that arrived while `dispatching` was true.
    cancel_pending: AtomicBool,
    /// Last known working directory, tracked from the status record.
    cwd: StdMutex<Option<String>>,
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

/// Removes the registered [`ActiveCommand`] when the command finishes.
struct ActiveGuard<'a> {
    inner: &'a Inner,
    cancelled: Arc<AtomicBool>,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.inner.active.lock().unwrap_or_else(|p| p.into_inner());
        if active
            .as_ref()
            .is_some_and(|entry| Arc::ptr_eq(&entry.cancelled, &self.cancelled))
        {
            *active = None;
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
                active: StdMutex::new(None),
                dispatching: AtomicBool::new(false),
                cancel_pending: AtomicBool::new(false),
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
        if let Some(session) = session {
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
            return Ok(session.clone());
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

    /// Drop the cached session so the next command reconnects.
    async fn invalidate_session(&self) {
        let mut guard = self.inner.session.lock().await;
        *guard = None;
    }

    /// Fire-and-forget Signal for the running pipeline. Safe to call from
    /// any task: it only snapshots [`ActiveCommand`].
    async fn request_cancel(&self) {
        let active = self
            .inner
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(active) = active {
            if !active.cancelled.swap(true, Ordering::SeqCst) {
                let _ = active
                    .client
                    .signal_for(&active.shell_id, active.command_id)
                    .await;
            }
        } else if self.inner.dispatching.load(Ordering::SeqCst) {
            // The command is between session setup and active registration:
            // park the cancel so `drive_pipeline` acts on it as soon as the
            // command id is known.
            self.inner.cancel_pending.store(true, Ordering::SeqCst);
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
        let session = self.ensure_session().await?;
        let client = session.client.clone();

        let marker = format!("__FILAR_{}__", Uuid::new_v4());
        let script = Self::invocation_script(command, self.cwd_restore().as_deref(), &marker);
        let pid = Uuid::new_v4();
        let timeout = self.timeout();
        // The command budget covers dispatch too: Command and the continuation
        // Sends are HTTP round trips and must not get a fresh timeout each.
        let started = Instant::now();
        let deadline = started + timeout;
        // Arm the dispatch window: a cancel that lands between here and the
        // active-command registration below must not be lost.
        self.inner.dispatching.store(true, Ordering::SeqCst);

        // CREATE_PIPELINE goes to the wire as a CommandLine (first fragment
        // in Arguments); no END_OF_PIPELINE_INPUT is sent because the
        // pipeline is created with NoInput = true (pypsrp `invoke`).
        let create = protocol::psrp_message(
            protocol::MT_CREATE_PIPELINE,
            session.rpid,
            pid,
            &protocol::create_pipeline_payload(&script, &session.protocol_version),
        );
        if self.inner.cancel_pending.swap(false, Ordering::SeqCst) {
            self.inner.dispatching.store(false, Ordering::SeqCst);
            return Err(CoreError::Other("WinRM command was cancelled before dispatch".into()));
        }
        let command_id = match client.start_pipeline(&session, create).await {
            Ok((command_id, _pipeline_pid)) => command_id,
            Err(error) => {
                self.inner.dispatching.store(false, Ordering::SeqCst);
                let active = ActiveCommand {
                    client: client.clone(),
                    shell_id: session.shell_id.clone(),
                    command_id: pid,
                    cancelled: Arc::new(AtomicBool::new(false)),
                };
                return self.after_dispatch_error(error, &active).await;
            }
        };
        self.inner.dispatching.store(false, Ordering::SeqCst);

        let active = ActiveCommand {
            client: client.clone(),
            shell_id: session.shell_id.clone(),
            command_id,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        if self.inner.cancel_pending.swap(false, Ordering::SeqCst) {
            // The cancel raced the Command dispatch: the pipeline exists on
            // the server now, so signal it before reporting the error.
            let _ = client.signal_for(&session.shell_id, command_id).await;
            return Err(CoreError::Other("WinRM command was cancelled during dispatch".into()));
        }
        {
            let mut slot = self.inner.active.lock().unwrap_or_else(|p| p.into_inner());
            *slot = Some(active.clone());
        }
        let _guard = ActiveGuard {
            inner: &self.inner,
            cancelled: active.cancelled.clone(),
        };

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
            if Instant::now() > deadline {
                self.request_cancel().await;
                return Err(CoreError::Other(format!(
                    "WinRM command timed out after {}s",
                    timeout.as_secs()
                )));
            }
            let mut data = match client.receive(&session, &mut defragmenter, command_id, pid).await {
                Ok(data) => data,
                Err(error) => return self.after_dispatch_error(error, &active).await,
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

    /// Errors after the pipeline was created must never look retryable: the
    /// command may be running (or have run) remotely. Invalidate the session
    /// on connection loss so the next command reconnects, but report the
    /// outcome as indeterminate.
    async fn after_dispatch_error(
        &self,
        error: CoreError,
        active: &ActiveCommand,
    ) -> Result<CommandResult> {
        let _ = active.cancelled;
        if crate::error::is_connection_lost(&error) {
            self.invalidate_session().await;
            return Err(CoreError::Other(format!(
                "WinRM connection lost after command dispatch; result is indeterminate: {error}"
            )));
        }
        Err(error)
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
            if !active.cancelled.swap(true, Ordering::SeqCst) {
                let _ = active
                    .client
                    .signal_for(&active.shell_id, active.command_id)
                    .await;
            }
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
        self.request_cancel().await;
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
