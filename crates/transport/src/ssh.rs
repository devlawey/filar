//! SSH transport: persistent shell channel over `russh`.
//!
//! This module implements the core "killer feature" — a single persistent
//! SSH shell channel through which commands are executed with marker-based
//! boundary detection and exit-code extraction. **Zero files are created
//! on the remote machine.**

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use russh::client::{self, Handle, Msg};
use russh::keys::*;
use russh::{Channel, ChannelMsg, Disconnect};
use tokio::sync::{mpsc, Mutex, RwLock};
use tracing::{debug, info, warn};

use filar_core::{
    CoreError, EnvSecretProvider, HostKeyPolicy, Result, SecretProvider, SshTarget,
    DEFAULT_COMMAND_TIMEOUT_SECS,
};

use crate::shell_protocol::{
    command_marker_tag, command_payload, interrupt_command, is_marker_timeout, read_shell_pid,
    recv_until_marker, recv_until_marker_simple, shell_pid_request, sync_request, ChannelEvent,
    EventSource,
};
use crate::CommandResult;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default keepalive interval — send a keepalive if nothing is received from
/// the server for this long. Chosen well below typical NAT/idle-connection
/// timeouts so a resting session never dies.
const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// Default number of unanswered keepalives before the connection is considered
/// dead. `20s * 3 ≈ 60s` grace before russh tears the session down.
const DEFAULT_KEEPALIVE_MAX: usize = 3;

// ---------------------------------------------------------------------------
// Transport config
// ---------------------------------------------------------------------------

/// Tunables for the SSH transport.
///
/// Defaults keep an idle session alive effectively indefinitely (as long as
/// the network is up) and enable a single silent reconnect+retry when a command
/// is issued on a connection that died while resting.
#[derive(Debug, Clone)]
pub struct SshTransportConfig {
    /// Send a keepalive if nothing is received from the server for this long.
    /// `None` disables keepalive entirely.
    pub keepalive_interval: Option<Duration>,
    /// Number of unanswered keepalives after which the connection is closed.
    pub keepalive_max: usize,
    /// When `true`, a command that fails because the connection was lost
    /// *before dispatch* triggers one silent reconnect and a single retry,
    /// and a streak of command-marker timeouts (or a failed post-timeout
    /// resync) forces a reconnect of the dead channel (#684). A command
    /// that may already have executed is only retried when it is read-only.
    pub auto_reconnect: bool,
    /// How long to wait for a command's end-of-output marker before sending
    /// Ctrl-C and failing with `timeout waiting for command marker`.
    /// Default: [`DEFAULT_COMMAND_TIMEOUT_SECS`] (5 minutes).
    pub command_timeout: Duration,
}

impl Default for SshTransportConfig {
    fn default() -> Self {
        Self {
            keepalive_interval: Some(DEFAULT_KEEPALIVE_INTERVAL),
            keepalive_max: DEFAULT_KEEPALIVE_MAX,
            auto_reconnect: true,
            command_timeout: Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
        }
    }
}

impl SshTransportConfig {
    /// Override the per-command marker-wait timeout.
    pub fn with_command_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }
}

// ---------------------------------------------------------------------------
// SSH client handler
// ---------------------------------------------------------------------------

/// Handler for SSH session events.
///
/// Implements TOFU (trust on first use) host key verification via a
/// `known_hosts` file at `~/.config/filar/known_hosts`.
pub(crate) struct SshHandler {
    /// Remote host (for known_hosts lookup).
    pub(crate) host: String,
    /// Remote port.
    pub(crate) port: u16,
    /// Host key verification policy.
    pub(crate) policy: HostKeyPolicy,
    /// Path to the known_hosts file.
    pub(crate) known_hosts_path: PathBuf,
}

impl client::Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &ssh_key::PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        let fingerprint = server_public_key.fingerprint(ssh_key::HashAlg::Sha256);
        let host_port = format!("{}:{}", self.host, self.port);
        Ok(verify_host_key(
            &self.known_hosts_path,
            &host_port,
            &fingerprint.to_string(),
            self.policy,
        ))
    }
}

/// Serialises "read known_hosts → compare → append" within the process
/// (#521): a fleet connects to several hosts at once, and two first
/// connections must neither interleave their writes nor both be trusted
/// with different keys for one host.
static KNOWN_HOSTS_LOCK: StdMutex<()> = StdMutex::new(());

/// Decide whether `fingerprint` is accepted for `host_port` under `policy`,
/// recording it under TOFU. Fails closed on every doubt.
fn verify_host_key(
    known_hosts: &Path,
    host_port: &str,
    fingerprint: &str,
    policy: HostKeyPolicy,
) -> bool {
    let _guard = KNOWN_HOSTS_LOCK.lock().unwrap_or_else(|poisoned| {
        // A panic while holding the lock may have left a partial entry; the
        // parser below reports it as a damaged line, so carry on and say so.
        warn!("known_hosts lock was poisoned by a panic; the file may hold a partial entry");
        poisoned.into_inner()
    });
    let known = match parse_known_hosts(known_hosts) {
        Ok(known) => known,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => KnownHosts::default(),
        Err(e) => {
            warn!(host = %host_port, error = %e, "failed to read known_hosts, rejecting host key");
            return false;
        }
    };
    match check_host_key(&known.entries, host_port, fingerprint) {
        HostKeyCheck::Match => {
            debug!(host = %host_port, "host key verified (matches known_hosts)");
            if !known.damaged.is_empty() {
                warn!(
                    path = %known_hosts.display(),
                    lines = ?known.damaged,
                    "known_hosts has damaged lines; fix or remove them"
                );
            }
            true
        }
        HostKeyCheck::Mismatch => {
            warn!(host = %host_port, "HOST KEY MISMATCH — possible MITM, rejecting");
            false
        }
        HostKeyCheck::New => match policy {
            HostKeyPolicy::Strict => {
                warn!(host = %host_port, "unknown host key (strict mode — rejecting)");
                false
            }
            // A damaged line may be this host's entry, unreadable: trusting
            // the key as a first sight would turn TOFU into "accept any".
            HostKeyPolicy::Tofu if !known.damaged.is_empty() => {
                warn!(
                    host = %host_port,
                    path = %known_hosts.display(),
                    lines = ?known.damaged,
                    "not trusting a new host key while known_hosts has damaged lines; \
                     fix or remove those lines and connect again"
                );
                false
            }
            HostKeyPolicy::Tofu => match append_known_hosts_entry(known_hosts, host_port, fingerprint) {
                Ok(()) => {
                    info!(host = %host_port, "host key added (TOFU)");
                    true
                }
                Err(e) => {
                    warn!(
                        host = %host_port,
                        error = %e,
                        "failed to write known_hosts entry, rejecting host key"
                    );
                    false
                }
            },
            HostKeyPolicy::AcceptNew => {
                info!(host = %host_port, "host key accepted (accept-new, not recorded)");
                true
            }
        },
    }
}

// ---------------------------------------------------------------------------
// Reader-task types
// ---------------------------------------------------------------------------

/// Commands sent **to** the channel-owning reader task.
#[derive(Debug)]
enum ChannelCmd {
    /// Write raw bytes to the SSH channel (payload, sync marker, etc.).
    Write(Vec<u8>),
}

// ---------------------------------------------------------------------------
// SshSession — persistent shell channel with reader-task
// ---------------------------------------------------------------------------

/// An SSH session maintaining a single persistent shell channel.
///
/// Commands are executed via [`SshSession::run`], which sends the command
/// followed by a marker `printf` and reads output until the marker is found.
/// Shell state (cwd, env) is preserved between commands because the channel
/// is never closed.
///
/// **Architecture:** A long-lived reader task owns the `Channel<Msg>` and is
/// the sole reader/writer. `run()` sends commands and reads events through
/// `mpsc` channels, while `cancel()` interrupts the running command over a
/// second, short-lived channel and does **not** compete for any lock held by
/// `run()`.
///
/// # Interrupting a command (#437)
///
/// The shell runs without a PTY (clean output, no echo), so there is no
/// terminal line discipline to turn a Ctrl-C byte into `SIGINT`: writing
/// `0x03` to the shell's stdin interrupted nothing, and the byte was glued to
/// the front of the *next* command, which then failed. Instead the session
/// learns its shell's PID when it connects, and `cancel()` opens an `exec`
/// channel on the same connection that sends `SIGINT` to that shell's child
/// processes — the running command — with POSIX `ps`, `awk` and `kill`.
/// Nothing is written to the remote disk. The shell itself survives, prints
/// the command's marker with the interrupted exit code, and is ready for the
/// next command.
pub struct SshSession {
    /// Sender to the reader task (write data, send interrupts).
    cmd_tx: mpsc::Sender<ChannelCmd>,
    /// Lightweight per-command mutex — serialises commands but is NOT
    /// needed by `cancel()`.
    run_lock: Mutex<()>,
    /// Event receiver from the reader task, wrapped in a mutex so `run()`
    /// can call `recv()` (which needs `&mut`). `cancel()` never touches this.
    event_rx: Mutex<mpsc::UnboundedReceiver<ChannelEvent>>,
    /// SSH session handle: opens side channels (interrupt, SFTP, tunnels)
    /// and disconnects in `close()`. Every `Handle` method takes `&self` and
    /// the handle is `Sync`, so no lock; it is shared (`Arc`) with the task
    /// that supervises a tunnel open (#719), so a slow open — sshd answers
    /// only after its own TCP connect — runs outside any of our locks.
    session: Arc<Handle<SshHandler>>,
    /// Monotonic counter for request IDs.
    req_counter: AtomicU64,
    /// PID of the remote shell, learned at connect (`$$`); `cancel()`
    /// interrupts its children. `None` if the shell did not report it.
    shell_pid: Option<u32>,
    /// Set to `true` when teardown is intentional (`close()` or being replaced
    /// on reconnect). The reader task reads this to decide whether a channel
    /// closure is expected (INFO) or unexpected (WARN).
    shutdown: Arc<AtomicBool>,
    /// Per-command marker-wait timeout from [`SshTransportConfig`].
    command_timeout: Duration,
}

/// Connect to `target`, verify its host key and authenticate — without
/// opening any channel. Shared by the shell session and SFTP (#533) so both
/// go through the same host-key check and the same secret sources.
pub(crate) async fn connect_authenticated(
    target: &SshTarget,
    cfg: &SshTransportConfig,
    secrets: &dyn SecretProvider,
) -> Result<Handle<SshHandler>> {
    let config = Arc::new(client::Config {
        // Keep the inactivity guard well above the keepalive interval so a
        // healthy session (keepalives answered) never trips it.
        inactivity_timeout: Some(Duration::from_secs(300)),
        keepalive_interval: cfg.keepalive_interval,
        keepalive_max: cfg.keepalive_max,
        ..<_>::default()
    });

    let addr = (target.host.as_str(), target.port);
    info!(host = %target.host, port = target.port, user = %target.user, "connecting via SSH");

    let handler = SshHandler {
        host: target.host.clone(),
        port: target.port,
        policy: target.host_key_policy,
        known_hosts_path: known_hosts_path(),
    };
    let mut session = client::connect(config, addr, handler)
        .await
        .map_err(|e| CoreError::Other(format!("SSH connect failed: {e}")))?;

    crate::auth::authenticate(&mut session, target, secrets).await?;
    Ok(session)
}

/// Ask the server to run subsystem `name` on `channel` and wait for its
/// answer: a refusal (subsystem not configured in sshd) is an error naming it,
/// not a silent hang later.
pub(crate) async fn request_subsystem(
    mut channel: Channel<Msg>,
    name: &str,
) -> Result<Channel<Msg>> {
    channel
        .request_subsystem(true, name)
        .await
        .map_err(|e| CoreError::Other(format!("failed to request the {name} subsystem: {e}")))?;
    let answer = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure) => {
                    return Err(CoreError::Other(format!(
                        "the server refused the {name} subsystem (disabled in sshd?)"
                    )))
                }
                Some(_) => continue,
                None => {
                    return Err(CoreError::Other(format!(
                        "channel closed while requesting the {name} subsystem"
                    )))
                }
            }
        }
    })
    .await
    .map_err(|_| CoreError::Other(format!("no answer to the {name} subsystem request")))?;
    answer.map(|()| channel)
}

impl SshSession {
    /// Connect to an SSH target with the default transport config.
    ///
    /// Secrets (the SSH password for `SshAuth::Password`) are resolved through
    /// the default [`EnvSecretProvider`], preserving the `SSH_PASSWORD` env-var
    /// behaviour for TUI/desktop. External consumers that don't use env should
    /// call [`SshSession::connect_with_config_and_provider`].
    pub async fn connect(target: &SshTarget) -> Result<Self> {
        Self::connect_with_config(target, &SshTransportConfig::default()).await
    }

    /// Connect with an explicit transport config, resolving secrets through the
    /// default [`EnvSecretProvider`].
    pub async fn connect_with_config(
        target: &SshTarget,
        cfg: &SshTransportConfig,
    ) -> Result<Self> {
        Self::connect_with_config_and_provider(target, cfg, &EnvSecretProvider::new()).await
    }

    /// Connect to an SSH target, authenticate, open a shell channel, and
    /// synchronise the initial output.
    ///
    /// `cfg` controls keepalive; keepalive is what keeps an idle session from
    /// being reaped by the server/NAT after a few minutes of no traffic.
    ///
    /// `secrets` supplies the SSH password for `SshAuth::Password` (looked up as
    /// `"SSH_PASSWORD"`) when no explicit password is set on the target. This is
    /// the single point where the password is obtained — no direct env reads.
    pub async fn connect_with_config_and_provider(
        target: &SshTarget,
        cfg: &SshTransportConfig,
        secrets: &dyn SecretProvider,
    ) -> Result<Self> {
        let session = connect_authenticated(target, cfg, secrets).await?;

        // ── Open persistent shell channel ──────────────────────────────
        let mut channel = session
            .channel_open_session()
            .await
            .map_err(|e| CoreError::Other(format!("failed to open channel: {e}")))?;

        // Request a shell (no PTY — we want clean output without echo).
        channel
            .request_shell(true)
            .await
            .map_err(|e| CoreError::Other(format!("failed to request shell: {e}")))?;

        // ── Sync: drain initial shell output ───────────────────────────
        // Send a unique sync marker and wait for it to appear. This is done
        // directly on the channel BEFORE spawning the reader task.
        let (sync_cmd, sync_marker) = sync_request();
        channel
            .data(sync_cmd.as_bytes())
            .await
            .map_err(|e| CoreError::Other(format!("failed to send sync marker: {e}")))?;

        recv_until_marker_simple(
            &mut ShellChannel(&mut channel),
            &sync_marker,
            Duration::from_secs(10),
        )
        .await?;

        // ── Learn the shell's PID (for `cancel`) ──────────────────────
        // Not fatal: without it a command cannot be interrupted, but it
        // still runs.
        let (pid_cmd, pid_tag) = shell_pid_request();
        let shell_pid = match channel.data(pid_cmd.as_bytes()).await {
            Ok(()) => {
                read_shell_pid(&mut ShellChannel(&mut channel), &pid_tag, Duration::from_secs(10))
                    .await
            }
            Err(_) => None,
        };
        if shell_pid.is_none() {
            warn!("SSH shell did not report its PID — commands cannot be interrupted");
        }

        // ── Spawn reader task ──────────────────────────────────────────
        // The task is the sole owner of `Channel<Msg>` from this point on.
        let (cmd_tx, cmd_rx) = mpsc::channel::<ChannelCmd>(16);
        let (event_tx, event_rx) = mpsc::unbounded_channel::<ChannelEvent>();

        let shutdown = Arc::new(AtomicBool::new(false));
        tokio::spawn(reader_task(channel, cmd_rx, event_tx, shutdown.clone()));

        info!("SSH shell channel ready and synchronised");

        Ok(Self {
            cmd_tx,
            run_lock: Mutex::new(()),
            event_rx: Mutex::new(event_rx),
            session: Arc::new(session),
            req_counter: AtomicU64::new(0),
            shell_pid,
            shutdown,
            command_timeout: cfg.command_timeout,
        })
    }

    /// Execute a command on the remote shell and return its output.
    ///
    /// The command is sent to the persistent shell channel followed by a
    /// marker `printf` that emits a unique line with the exit code. Output
    /// is collected until the marker is found.
    ///
    /// If the command times out, Ctrl-C is sent to the shell and a resync
    /// marker is used to restore the channel to a known state.
    pub async fn run(&self, command: &str) -> Result<CommandResult> {
        // Serialize commands — only one `run()` at a time.
        let _guard = self.run_lock.lock().await;

        let req_id = self.req_counter.fetch_add(1, Ordering::Relaxed);
        let marker_tag = command_marker_tag(req_id);

        // Build the full payload: <command>\n printf marker with exit + PWD\n
        let payload = command_payload(command, &marker_tag);

        let start = Instant::now();

        // Lock the event receiver. `cancel()` never touches this mutex.
        let mut event_rx = self.event_rx.lock().await;

        // Drain any stale events from a previous command BEFORE sending
        // the new payload — otherwise fast commands' output could be
        // discarded as "stale".
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(10), event_rx.recv()).await
        {
            // Log only metadata — raw output may contain secrets.
            let (kind, len) = match &event {
                ChannelEvent::Data(text) => ("stdout", text.len()),
                ChannelEvent::Stderr(text) => ("stderr", text.len()),
                ChannelEvent::Closed => ("closed", 0),
            };
            debug!(kind, len, "draining stale event");
        }

        // Send the payload to the reader task (which owns the channel).
        //
        // A failure here means the reader task is already gone (the channel
        // died — typically an idle session reaped by the server/NAT). Crucially,
        // the command bytes have NOT reached the wire yet, so this is the one
        // point where an automatic reconnect+retry is safe — signalled via the
        // dedicated `ConnectionLost` variant.
        self.cmd_tx
            .send(ChannelCmd::Write(payload.into_bytes()))
            .await
            .map_err(|_| CoreError::ConnectionLost("ssh channel task closed".into()))?;

        // Read events until we find the marker — without holding any lock
        // that `cancel()` needs.
        match recv_until_marker(&mut *event_rx, &marker_tag, self.command_timeout).await {
            Ok((stdout, stderr, exit_code, cwd)) => {
                let duration = start.elapsed();
                Ok(CommandResult {
                    stdout,
                    stderr,
                    exit_code,
                    duration,
                    cwd,
                })
            }
            Err(e) => {
                // Command timed out or failed. Send Ctrl-C to interrupt
                // any running process, then resync the shell.
                warn!(error = %e, "command timed out, interrupting it and resyncing");
                if let Err(e) = self.cancel().await {
                    warn!(error = %e, "could not interrupt the timed-out command");
                }
                // Drain any remaining output and resync. A failed resync
                // means the channel is dead weight: say so on the error so
                // the executor can force a reconnect instead of letting the
                // next command hit the same wall (#684).
                let (sync_cmd, sync_marker) = sync_request();
                let resync_ok = match self.cmd_tx.send(ChannelCmd::Write(sync_cmd.into_bytes())).await
                {
                    Ok(()) => {
                        recv_until_marker_simple(&mut *event_rx, &sync_marker, Duration::from_secs(10))
                            .await
                            .is_ok()
                    }
                    Err(_) => false,
                };
                if resync_ok {
                    Err(e)
                } else {
                    Err(CoreError::Other(format!(
                        "{e} ({RESYNC_FAILED_NOTE})"
                    )))
                }
            }
        }
    }

    /// Interrupt the currently running command (`SIGINT` to the shell's
    /// children — see the type docs for why not a Ctrl-C byte).
    ///
    /// Opens a short-lived `exec` channel on the same connection; it does
    /// **not** acquire any lock that `run()` holds, so it works even while
    /// a command is executing. With no command running there is nothing to
    /// signal, and it succeeds.
    ///
    /// Returns an error when the interrupt could not be confirmed: the shell
    /// never reported its PID at connect, a `kill` failed, the `exec` exited
    /// non-zero or without a status, or it did not finish in time — so a
    /// caller never takes a failed interrupt for a stopped command.
    pub async fn cancel(&self) -> Result<()> {
        let pid = self.shell_pid.ok_or_else(|| {
            CoreError::Other("cannot interrupt: the remote shell did not report its PID".into())
        })?;
        let mut channel = self
            .session
            .channel_open_session()
            .await
            .map_err(|e| CoreError::Other(format!("failed to open interrupt channel: {e}")))?;
        channel
            .exec(true, interrupt_command(pid))
            .await
            .map_err(|e| CoreError::Other(format!("failed to send interrupt: {e}")))?;
        // Wait for the `kill` to finish, bounded: the interrupt must not
        // become a second thing to wait on.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut exit_status = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, channel.wait()).await {
                Ok(Some(ChannelMsg::ExitStatus { exit_status: code })) => exit_status = Some(code),
                Ok(Some(ChannelMsg::Close)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(_) => {
                    return Err(CoreError::Other(
                        "interrupt did not finish in time — the command may still be running".into(),
                    ))
                }
            }
        }
        match exit_status {
            Some(0) => Ok(()),
            Some(code) => Err(CoreError::Other(format!(
                "interrupt failed on the host (exit {code}) — the command may still be running"
            ))),
            None => Err(CoreError::Other(
                "interrupt channel closed without an exit status — the command may still be running"
                    .into(),
            )),
        }
    }

    /// Mark this session as intentionally shutting down.
    ///
    /// Signals the reader task that an imminent channel closure is expected, so
    /// it logs at INFO rather than WARN. Used both by [`close`](Self::close) and
    /// when the session is replaced during a reconnect.
    pub(crate) fn mark_shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }

    /// Open a new session channel on this connection (for a subsystem such
    /// as `sftp`, #533). The shell channel, its cwd and a running command are
    /// not touched.
    pub(crate) async fn open_channel(&self) -> Result<Channel<Msg>> {
        self.session
            .channel_open_session()
            .await
            .map_err(|e| CoreError::Other(format!("failed to open channel: {e}")))
    }

    /// Ask sshd to open a TCP connection to `host:port` over a `direct-tcpip`
    /// channel (#719). The request runs in its own task that owns a share of
    /// the handle, so the caller holds no lock while sshd connects; the
    /// channel arrives on the returned receiver. If the caller has gone by
    /// the time sshd accepts (timeout, cancelled operation), the task closes
    /// the channel instead of leaving it open until the connection ends.
    pub(crate) fn spawn_direct_tcpip(
        &self,
        host: &str,
        port: u16,
    ) -> tokio::sync::oneshot::Receiver<Result<Channel<Msg>>> {
        let handle = Arc::clone(&self.session);
        let host = host.to_string();
        let open = async move {
            handle
                .channel_open_direct_tcpip(
                    host.as_str(),
                    u32::from(port),
                    crate::tunnel::ORIGINATOR_ADDRESS,
                    crate::tunnel::ORIGINATOR_PORT,
                )
                .await
                .map_err(|e| {
                    CoreError::Other(format!(
                        "the SSH server did not open a tunnel to {host}:{port}: {e}"
                    ))
                })
        };
        crate::tunnel::spawn_open(open, |channel: Channel<Msg>| async move {
            debug!("closing a tunnel channel accepted after its opener left");
            let _ = channel.close().await;
        })
    }

    /// Disconnect the SSH session.
    pub async fn close(&self) -> Result<()> {
        self.mark_shutdown();
        let _ = self
            .session
            .disconnect(Disconnect::ByApplication, "", "English")
            .await;
        info!("SSH session closed");
        Ok(())
    }
}

/// A russh shell channel read directly as an [`EventSource`] — only before
/// the reader task takes it over (initial sync, the shell's PID). stdout and
/// stderr (`ExtendedData` with `ext == 1`) become events; EOF and close become
/// [`ChannelEvent::Closed`]; everything else is skipped.
struct ShellChannel<'a>(&'a mut Channel<Msg>);

impl EventSource for ShellChannel<'_> {
    async fn next_event(&mut self) -> Option<ChannelEvent> {
        loop {
            match self.0.wait().await? {
                ChannelMsg::Data { ref data } => {
                    return Some(ChannelEvent::Data(String::from_utf8_lossy(data).to_string()))
                }
                ChannelMsg::ExtendedData { ref data, ext: 1 } => {
                    return Some(ChannelEvent::Stderr(String::from_utf8_lossy(data).to_string()))
                }
                ChannelMsg::Eof | ChannelMsg::Close => return Some(ChannelEvent::Closed),
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Reader task — sole owner of `Channel<Msg>`
// ---------------------------------------------------------------------------

/// Long-lived task that owns the SSH `Channel` and is the sole reader/writer.
///
/// It accepts commands (`Write`, `Interrupt`) via `cmd_rx` and forwards
/// channel events (`Data`, `Stderr`, `Closed`) via `event_tx`.
async fn reader_task(
    mut channel: Channel<Msg>,
    mut cmd_rx: mpsc::Receiver<ChannelCmd>,
    event_tx: mpsc::UnboundedSender<ChannelEvent>,
    shutdown: Arc<AtomicBool>,
) {
    debug!("SSH reader task started");
    loop {
        tokio::select! {
            // ── Incoming commands ──────────────────────────────────────
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(ChannelCmd::Write(data)) => {
                        if let Err(e) = channel.data(&data[..]).await {
                            warn!(error = %e, "reader: failed to write to channel");
                            let _ = event_tx.send(ChannelEvent::Closed);
                            break;
                        }
                    }
                    None => {
                        // cmd_tx dropped — SshSession is shutting down.
                        debug!("reader: cmd_rx closed, exiting");
                        break;
                    }
                }
            }
            // ── Channel events ─────────────────────────────────────────
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { ref data }) => {
                        let text = String::from_utf8_lossy(data.as_ref()).to_string();
                        if event_tx.send(ChannelEvent::Data(text)).is_err() {
                            // event_rx dropped — no one is listening.
                            debug!("reader: event_tx closed, exiting");
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                        debug!(len = data.len(), "stderr data received from SSH channel");
                        let text = String::from_utf8_lossy(data.as_ref()).to_string();
                        if event_tx.send(ChannelEvent::Stderr(text)).is_err() {
                            debug!("reader: event_tx closed, exiting");
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { .. }) => {
                        // Other extended data — ignore.
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                        // Expected closure (we are tearing the session down) is
                        // routine — log at INFO. An unexpected closure (idle
                        // reap, network drop) is worth a WARN and, via the chat
                        // log mirror, is surfaced to the user.
                        if shutdown.load(Ordering::Relaxed) {
                            info!("reader: channel closed (shutdown)");
                        } else {
                            warn!("reader: channel closed unexpectedly (EOF/Close/None)");
                        }
                        let _ = event_tx.send(ChannelEvent::Closed);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    debug!("SSH reader task exited");
}

// ---------------------------------------------------------------------------
// SshExecutor — CommandExecutor impl
// ---------------------------------------------------------------------------

/// [`CommandExecutor`] implementation backed by an SSH session.
///
/// The session lives behind an [`RwLock`] so it can be swapped out on
/// reconnect without disturbing in-flight readers. `run()`/`cancel()` take a
/// *read* guard (they run concurrently — `cancel()` must work while `run()` is
/// awaiting), while a reconnect briefly takes the *write* guard to install a
/// fresh session.
pub struct SshExecutor {
    session: RwLock<SshSession>,
    /// Target + credentials, retained so a dropped connection can be re-dialled
    /// with the same parameters. Held in memory only (never logged).
    target: SshTarget,
    config: SshTransportConfig,
    /// Secret provider used to resolve the SSH password on connect and on every
    /// auto-reconnect. Retained so re-dialling uses the same credential source.
    secrets: Arc<dyn SecretProvider>,
    /// Last `$PWD` reported by the command marker (or [`set_cwd`]).
    last_cwd: StdMutex<Option<String>>,
    /// Applied once as `cd … &&` on the next [`run`] (user-approved command).
    pending_cwd: StdMutex<Option<String>>,
    /// Marker timeouts in a row, reset by any successful command (#684).
    consecutive_timeouts: AtomicU32,
}

impl SshExecutor {
    /// Create a new SSH executor by connecting to the given target with the
    /// default transport config, resolving secrets through the default
    /// [`EnvSecretProvider`] (preserves TUI/desktop `SSH_PASSWORD` env-var
    /// behaviour).
    pub async fn connect(target: &SshTarget) -> Result<Self> {
        Self::connect_with_config(target, SshTransportConfig::default()).await
    }

    /// Create a new SSH executor with an explicit transport config, resolving
    /// secrets through the default [`EnvSecretProvider`].
    pub async fn connect_with_config(
        target: &SshTarget,
        config: SshTransportConfig,
    ) -> Result<Self> {
        Self::connect_with_provider(target, config, Arc::new(EnvSecretProvider::new())).await
    }

    /// Create a new SSH executor with an explicit transport config and secret
    /// provider.
    ///
    /// External consumers (bots, mobile, FFI) that don't use environment
    /// variables should pass their own [`SecretProvider`] holding `SSH_PASSWORD`
    /// (or set the password explicitly on the target). The provider is retained
    /// and reused for every silent reconnect.
    pub async fn connect_with_provider(
        target: &SshTarget,
        config: SshTransportConfig,
        secrets: Arc<dyn SecretProvider>,
    ) -> Result<Self> {
        let session =
            SshSession::connect_with_config_and_provider(target, &config, &*secrets).await?;
        Ok(Self {
            session: RwLock::new(session),
            target: target.clone(),
            config,
            secrets,
            last_cwd: StdMutex::new(None),
            pending_cwd: StdMutex::new(None),
            consecutive_timeouts: AtomicU32::new(0),
        })
    }

    /// Close the underlying session.
    pub async fn close(&self) -> Result<()> {
        self.session.read().await.close().await
    }

    /// Open an SFTP channel on this executor's connection (#533). The shell,
    /// its cwd and a running command are untouched; the SFTP side lives until
    /// it is dropped or the connection goes away.
    pub async fn open_sftp(&self) -> Result<crate::sftp::SftpFileTransfer> {
        // Only opening the channel needs the session; the subsystem request
        // (up to its timeout) runs without holding it, so a reconnect is
        // never kept waiting (#540 review).
        let channel = self.session.read().await.open_channel().await?;
        let channel = request_subsystem(channel, "sftp").await?;
        crate::sftp::SftpFileTransfer::from_channel(channel, &self.target.name, None).await
    }

    /// Open a `direct-tcpip` tunnel to `host:port` (as resolved by the SSH
    /// server) on this executor's connection (#719). Same host key and
    /// authentication as the shell; nothing runs on the remote side. The
    /// shell, its cwd and a running command are untouched, and no lock is
    /// held while sshd connects, so `cancel()` and a reconnect never wait on
    /// a tunnel being opened.
    ///
    /// Opening is bounded by `timeout` (see
    /// [`DEFAULT_TUNNEL_OPEN_TIMEOUT`](crate::tunnel::DEFAULT_TUNNEL_OPEN_TIMEOUT));
    /// dropping the returned future abandons the request. The tunnel does not
    /// survive a reconnect of the executor: the old connection, and every
    /// tunnel on it, goes away, so the consumer opens a new one.
    pub async fn open_tunnel(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<crate::tunnel::SshTunnel> {
        crate::tunnel::validate_tunnel_target(host, port)?;
        // One deadline covers taking the session (a queued reconnect can make
        // that wait) and sshd's answer. The read guard is held only to start
        // the request, never while sshd connects, so neither a reconnect nor
        // `cancel()` waits on a tunnel being opened.
        let channel = crate::tunnel::open_with_timeout(
            async {
                let pending = self.session.read().await.spawn_direct_tcpip(host, port);
                crate::tunnel::await_open(pending).await
            },
            timeout,
            host,
            port,
        )
        .await?;
        info!(host, port, "SSH tunnel opened");
        Ok(crate::tunnel::SshTunnel::from_io(channel.into_stream(), host, port))
    }

    fn store_cwd_from(&self, result: &Result<CommandResult>) {
        if let Ok(r) = result {
            if let Some(cwd) = r.cwd.as_deref().filter(|p| crate::is_safe_cwd(p)) {
                *lock_state(&self.last_cwd) = Some(cwd.to_string());
            }
        }
    }

    /// Prefix `cd … &&` if a tab cwd is pending. Does not consume the
    /// pending value until the command has been dispatched (see
    /// [`clear_pending_cwd`]).
    fn prefixed_command(&self, command: &str) -> String {
        let pending = lock_state(&self.pending_cwd).clone();
        match pending.as_deref().and_then(crate::posix_cd_command) {
            Some(cd) => format!("{cd} && {command}"),
            None => command.to_string(),
        }
    }

    fn clear_pending_cwd(&self) {
        *lock_state(&self.pending_cwd) = None;
    }

    /// Run `cd <cwd>` on a *specific* session — called before the session
    /// is installed, so no concurrent command can ever observe a shell
    /// that still sits in the login directory (#687 review).
    async fn restore_cwd_on(
        &self,
        session: &SshSession,
        target: &Option<String>,
    ) -> std::result::Result<(), RestoreFailure> {
        let Some(cwd) = target else {
            return Ok(());
        };
        let Some(cd) = crate::posix_cd_command(cwd) else {
            // Every writer filters through `is_safe_cwd`, so this is
            // practically unreachable — but treating an unquotable path
            // as "restored" would install a login-directory shell while
            // `current_cwd()` keeps reporting the old path (#687
            // review). Fail instead: the session is discarded and the
            // stale path forgotten.
            return Err(RestoreFailure::Rejected(CoreError::Other(format!(
                "reconnected, but the stored working directory `{cwd}` cannot be \
                 restored (rejected by the cwd safety checks)"
            ))));
        };
        // A failure to RUN the `cd` is a transport problem — it says the
        // link died mid-`cd`, nothing about the directory (#687 review).
        let result = session.run(&cd).await.map_err(RestoreFailure::Transport)?;
        match result.exit_code {
            Some(0) => Ok(()),
            other => Err(RestoreFailure::Rejected(CoreError::Other(format!(
                "reconnected, but restoring the working directory `{cwd}` failed (exit {other:?})"
            )))),
        }
    }

    /// Re-dial and swap in a fresh session, with a growing pause between
    /// attempts (#684). The dial and the pause run without the session
    /// guard — only the swap takes it — so a `cancel()` in flight is never
    /// stuck behind a reconnect.
    ///
    /// The working directory is restored on the fresh session *before*
    /// the swap (#687 review): a concurrent command can never run on a
    /// shell that still sits in the login directory. A session whose cwd
    /// could not be restored is dropped without being installed, so a
    /// later command cannot silently run from the wrong directory; the
    /// stale cwd state is then forgotten, so the next reconnect starts
    /// clean instead of failing on the same dead path forever.
    ///
    /// Simplicity note (#687): the restore target is read once per
    /// attempt and is NOT atomic with the swap — a command or a `set_cwd`
    /// landing in the millisecond window between them can leave the
    /// installed shell one step behind the reported cwd until the next
    /// command's marker re-syncs `last_cwd`. That is an accepted
    /// trade-off: the window is tiny, the outcome is self-healing, and
    /// closing it proved to cost far more complexity than it saves.
    async fn reconnect_with_backoff(&self, attempts: u32) -> Result<()> {
        let mut last_err: Option<CoreError> = None;
        // Sticky: a dial failure afterwards must not erase the fact that
        // the stored cwd already proved unrestorable (#687 review).
        let mut cwd_restore_failed = false;
        for attempt in 1..=attempts.max(1) {
            if attempt > 1 {
                tokio::time::sleep(Duration::from_secs(u64::from(attempt - 1))).await;
            }
            // Every dial is bounded (#687 review): an endpoint that
            // accepts TCP but never speaks SSH would otherwise hang this
            // loop — and every command waiting on it — forever.
            let dialed = tokio::time::timeout(
                RECONNECT_DIAL_TIMEOUT,
                SshSession::connect_with_config_and_provider(
                    &self.target,
                    &self.config,
                    &*self.secrets,
                ),
            )
            .await;
            let fresh = match dialed {
                Ok(Ok(fresh)) => fresh,
                Ok(Err(e)) => {
                    warn!(attempt, error = %e, "ssh reconnect attempt failed");
                    last_err = Some(e);
                    continue;
                }
                Err(_) => {
                    warn!(attempt, "ssh reconnect attempt timed out");
                    last_err = Some(CoreError::Other(format!(
                        "ssh reconnect attempt timed out after {}s",
                        RECONNECT_DIAL_TIMEOUT.as_secs()
                    )));
                    continue;
                }
            };
            // Restore the working directory BEFORE the swap (#687
            // review): a concurrent command can never run on a shell
            // that still sits in the login directory. The pending
            // selection is captured together with the target, so the
            // clear after the swap removes exactly what the restore
            // applied.
            let attempted_pending = lock_state(&self.pending_cwd).clone();
            let target = attempted_pending
                .clone()
                .or_else(|| lock_state(&self.last_cwd).clone());
            match self.restore_cwd_on(&fresh, &target).await {
                Ok(()) => {}
                Err(RestoreFailure::Rejected(e)) => {
                    warn!(attempt, error = %e, "ssh reconnect: cwd restore failed, session discarded");
                    cwd_restore_failed = true;
                    last_err = Some(e);
                    continue;
                }
                Err(RestoreFailure::Transport(e)) => {
                    warn!(attempt, error = %e, "ssh reconnect: cwd restore hit a transport error, session discarded");
                    last_err = Some(e);
                    continue;
                }
            }
            // Install the fresh session, then disconnect the old one.
            let old = {
                let mut guard = self.session.write().await;
                let old = std::mem::replace(&mut *guard, fresh);
                // The replacement starts with a clean timeout streak
                // (#687 review): nothing from the old session survives.
                self.consecutive_timeouts.store(0, Ordering::Relaxed);
                old
            };
            // A reconnect after marker timeouts (#684) can replace a
            // connection that is still alive; dropping its handle would not
            // end it while a tunnel (#719) or SFTP channel still holds it.
            // Disconnect explicitly — outside the write guard — so nothing on
            // the old connection outlives the swap. `close()` also marks the
            // shutdown as expected for its reader task.
            let _ = old.close().await;
            // The restore physically moved the fresh shell to the pending
            // target: clear exactly the selection it applied, or the next
            // command would re-apply a relative `cd` (#687 review). A
            // `set_cwd` that landed mid-reconnect is newer and survives.
            // NOTE: the equality is the exact `Option<String>` value —
            // any change of `pending_cwd`'s type must revisit this
            // comparison (#687 review).
            let mut pending = lock_state(&self.pending_cwd);
            if *pending == attempted_pending {
                *pending = None;
            }
            drop(pending);
            return Ok(());
        }
        if cwd_restore_failed {
            // The stored cwd proved unrestorable (e.g. the directory is
            // gone): forget it, so the next reconnect is not poisoned by
            // the same dead path and `current_cwd()` stops reporting a
            // directory no shell is in. The retained session is marked
            // for shutdown: its next command fails and reconnects into an
            // honest shell instead of reporting the dead path back.
            *lock_state(&self.pending_cwd) = None;
            *lock_state(&self.last_cwd) = None;
            self.session.read().await.mark_shutdown();
        }
        Err(last_err.unwrap_or_else(|| CoreError::Other("reconnect attempts exhausted".into())))
    }

    /// Record a post-reconnect retry's outcome (#687 review): a marker
    /// timeout counts towards the streak (the swap already reset it, so
    /// this adds on top of a clean slate). If the post-timeout resync
    /// died too, the freshly installed session is dead weight — force one
    /// more reconnect so the next command does not hit the same wall.
    ///
    /// MUST be called without holding a session guard: the eager
    /// reconnect takes the write guard. Each retry's outcome is recorded
    /// exactly once — recording the same retry twice would double-count.
    async fn record_retry_outcome(&self, retry: &Result<CommandResult>) {
        self.consecutive_timeouts
            .fetch_add(retry_streak_delta(retry), Ordering::Relaxed);
        let Err(e) = retry else {
            return;
        };
        if is_marker_timeout(e) && is_session_unusable(e) {
            warn!("ssh: the replacement session's resync failed — forcing another reconnect");
            // On success the swap resets the streak; on failure the
            // counted timeout stays, so the next timeout triggers the
            // forced reconnect it needs.
            let _ = self.reconnect_with_backoff(FORCED_RECONNECT_ATTEMPTS).await;
        }
    }
}

fn lock_state<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why a cwd restore failed (#687 review): only an explicit rejection
/// (the `cd` ran and failed, or the path is unquotable) proves the
/// directory dead; a transport error means the link died mid-`cd`, so
/// the cwd must be kept.
#[derive(Debug)]
enum RestoreFailure {
    Rejected(CoreError),
    Transport(CoreError),
}

/// Note appended to a marker-timeout error when the post-timeout resync
/// failed too — the session is dead weight and only a reconnect helps
/// (#684).
const RESYNC_FAILED_NOTE: &str = "channel resync failed — session unusable";

/// Whether the error carries [`RESYNC_FAILED_NOTE`].
fn is_session_unusable(err: &CoreError) -> bool {
    matches!(err, CoreError::Other(msg) if msg.contains(RESYNC_FAILED_NOTE))
}

/// Whether a marker-timeout failure justifies a forced reconnect (#684):
/// the resync after it proved the channel dead, or timeouts repeat — one
/// slow command must not trigger a reconnect on its own.
fn needs_forced_reconnect(consecutive_timeouts: u32, session_unusable: bool, auto_reconnect: bool) -> bool {
    auto_reconnect && (session_unusable || consecutive_timeouts >= 2)
}

/// Forced-reconnect attempts after repeated marker timeouts (#684), with a
/// growing pause between them (1s, 2s, …) — a flapping network gets a
/// chance to settle, a dead one fails within seconds.
const FORCED_RECONNECT_ATTEMPTS: u32 = 3;

/// Upper bound for one reconnect dial (#687 review): an endpoint that
/// accepts TCP but never sends its SSH identification would otherwise
/// hang the reconnect loop — and every command waiting on it — forever.
const RECONNECT_DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// What a post-reconnect retry's outcome adds to the timeout streak
/// (#687 review): a marker timeout adds one, anything else adds nothing
/// (the swap of the replacement session has already reset the streak, so
/// an earlier, unrelated timeout can never team up with a later one).
fn retry_streak_delta(retry: &Result<CommandResult>) -> u32 {
    match retry {
        Err(e) if is_marker_timeout(e) => 1,
        _ => 0,
    }
}

#[async_trait::async_trait]
impl crate::CommandExecutor for SshExecutor {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        let full_command = self.prefixed_command(command);
        // First attempt on the current session. The marker's cwd is
        // stored while the read guard is still held.
        let first = {
            let guard = self.session.read().await;
            let result = guard.run(&full_command).await;
            self.store_cwd_from(&result);
            result
        };

        // Reconnect only when the connection was lost *before* the command was
        // dispatched (the `ConnectionLost` variant). A command that may have
        // started executing surfaces as a different error and is never retried
        // automatically — this preserves the "no silent re-execution" invariant.
        let should_reconnect =
            self.config.auto_reconnect && matches!(first, Err(CoreError::ConnectionLost(_)));
        if should_reconnect {
            info!("ssh connection lost before dispatch — attempting one silent reconnect");
            let reconnect = self.reconnect_with_backoff(1).await;
            return match reconnect {
                Ok(()) => {
                    // Surfaced to the chat via the WARN→System log mirror (issue #57).
                    warn!("reconnected to {}:{}", self.target.host, self.target.port);

                    // Single retry on the fresh session. Its working
                    // directory was already restored before the swap —
                    // including a pending cwd — so the retry goes WITHOUT
                    // the `cd` prefix: re-applying it would apply a
                    // relative pending path twice (#687 review).
                    let retry = {
                        let guard = self.session.read().await;
                        let result = guard.run(command).await;
                        self.store_cwd_from(&result);
                        result
                    };
                    // The retry's read guard was dropped with its block
                    // above — this may take the write guard (#687 review).
                    self.record_retry_outcome(&retry).await;
                    retry
                }
                Err(reconnect_err) => {
                    warn!(error = %reconnect_err, "ssh reconnect failed");
                    // Return the original connection-lost error, not the
                    // reconnect failure — the user's command never ran.
                    first
                }
            };
        }

        // The command was dispatched (or at least was not lost before
        // dispatch), so its `cd` prefix is consumed (#684: kept intact
        // across a pre-dispatch reconnect above — the restore applies it).
        if !matches!(first, Err(CoreError::ConnectionLost(_))) {
            self.clear_pending_cwd();
        }

        // A marker timeout means the command was dispatched but its answer
        // never came (#684). One slow command is fine; a *streak* of timeouts
        // (or a resync that failed right away) means the channel is dead —
        // force a reconnect instead of letting every next command hit the
        // same wall.
        if let Err(e) = &first {
            if is_marker_timeout(e) {
                let n = self.consecutive_timeouts.fetch_add(1, Ordering::Relaxed) + 1;
                if needs_forced_reconnect(n, is_session_unusable(e), self.config.auto_reconnect) {
                    match self.reconnect_with_backoff(FORCED_RECONNECT_ATTEMPTS).await {
                        Ok(()) => {
                            // The swap already reset the timeout streak.
                            // One clear line, surfaced via the WARN→System mirror.
                            warn!(
                                "ssh: reconnected to {}:{} after {n} consecutive command timeout(s)",
                                self.target.host, self.target.port
                            );
                            // The command may or may not have run remotely
                            // before the timeout, so only a read-only command
                            // is safe to retry automatically. The fresh shell
                            // was already put back into the user's cwd before
                            // the swap — including a pending cwd — so the
                            // retry goes WITHOUT the `cd` prefix: re-applying
                            // it would apply a relative pending path twice
                            // (#687 review).
                            if crate::readonly::check_read_only(command).is_ok() {
                                info!("retrying the read-only command on the fresh session");
                                let retry = {
                                    let guard = self.session.read().await;
                                    let result = guard.run(command).await;
                                    self.store_cwd_from(&result);
                                    result
                                };
                                // The retry's read guard was dropped with
                                // its block above — this may take the
                                // write guard (#687 review).
                                self.record_retry_outcome(&retry).await;
                                return retry;
                            }
                            return Err(CoreError::Other(format!(
                                "ssh connection to {}:{} was re-established after {n} \
                                 consecutive command timeout(s); the command was not re-run \
                                 automatically because it is not read-only (it may or may not \
                                 have run remotely before the timeout) — check the remote state \
                                 and re-run it if needed",
                                self.target.host, self.target.port
                            )));
                        }
                        Err(reconnect_err) => {
                            warn!(error = %reconnect_err, "ssh reconnect after timeouts failed");
                            return first;
                        }
                    }
                }
                // Below the reconnect threshold: report the timeout as is.
                return first;
            }
            // Any other failure breaks the timeout streak.
            self.consecutive_timeouts.store(0, Ordering::Relaxed);
        } else {
            self.consecutive_timeouts.store(0, Ordering::Relaxed);
        }

        first
    }

    async fn cancel(&self) -> Result<()> {
        self.session.read().await.cancel().await
    }

    async fn set_cwd(&self, path: &str) -> Result<()> {
        let _ = crate::posix_cd_command(path)
            .ok_or_else(|| CoreError::Other("invalid cwd".into()))?;
        let path = path.trim().to_string();
        *lock_state(&self.pending_cwd) = Some(path.clone());
        // Only an ABSOLUTE selection updates the reported cwd: a relative
        // one ("..") would otherwise sit in `last_cwd` until the next
        // marker and a reconnect could restore it from the wrong base —
        // the fresh shell's login directory (#687 review).
        if path.starts_with('/') {
            *lock_state(&self.last_cwd) = Some(path);
        }
        Ok(())
    }

    async fn current_cwd(&self) -> Option<String> {
        self.last_cwd.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve the SSH password for `SshAuth::Password`.
///
/// Resolution order:
/// 1. An explicit password set on the target (`SshAuth::Password { password:
///    Some(..) }`) always wins — useful for bots/FFI that inject credentials
///    directly.
/// 2. Otherwise the secret is fetched from the [`SecretProvider`] under the
///    logical name `"SSH_PASSWORD"`. The default [`EnvSecretProvider`] maps this
///    to the `SSH_PASSWORD` environment variable, so TUI/desktop behaviour is
///    unchanged; env is never read directly by the transport.
pub(crate) fn resolve_ssh_password(
    password: &Option<String>,
    secrets: &dyn SecretProvider,
) -> Result<String> {
    match password {
        Some(p) => Ok(p.clone()),
        None => secrets.get("SSH_PASSWORD").map_err(|e| {
            // Keep the provider's underlying cause (e.g. a custom provider's
            // network/permission failure) instead of discarding it.
            CoreError::Secret(format!(
                "no SSH password available ({e}): set it explicitly via \
                 SshAuth::Password {{ password: Some(..) }}, or provide it through \
                 your SecretProvider under the name \"SSH_PASSWORD\" (the default \
                 EnvSecretProvider reads the SSH_PASSWORD environment variable)"
            ))
        }),
    }
}

/// Default SSH key path: `~/.ssh/id_ed25519` (falls back to `id_rsa`).
pub(crate) fn dirs_or_default() -> std::path::PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    let ed25519 = std::path::PathBuf::from(&home).join(".ssh/id_ed25519");
    if ed25519.exists() {
        return ed25519;
    }
    std::path::PathBuf::from(&home).join(".ssh/id_rsa")
}

/// Default known_hosts path: `~/.config/filar/known_hosts`.
pub(crate) fn known_hosts_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(&home)
        .join(".config")
        .join("filar")
        .join("known_hosts")
}

/// The first line of a known_hosts file filar creates.
const KNOWN_HOSTS_HEADER: &str = "# filar known_hosts — do not edit manually";

/// A parsed known_hosts file.
#[derive(Debug, Default)]
struct KnownHosts {
    /// `host:port → fingerprint` of every well-formed line.
    entries: HashMap<String, String>,
    /// 1-based numbers of lines that are not a well-formed entry — for
    /// example two entries glued together by an interleaved write (#521).
    damaged: Vec<usize>,
}

/// Parse known_hosts file contents. A line is an entry when it is exactly
/// `host:port SHA256:<base64>`; anything else that is not a comment or
/// blank is reported as damaged, never read as a host.
fn parse_known_hosts_contents(contents: &str) -> KnownHosts {
    let mut known = KnownHosts::default();
    for (index, line) in contents.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            [host, fp] if is_host_port(host) && is_sha256_fingerprint(fp) => {
                known.entries.insert(host.to_string(), fp.to_string());
            }
            _ => known.damaged.push(index + 1),
        }
    }
    known
}

/// `host:port` with a numeric port.
fn is_host_port(field: &str) -> bool {
    field
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// `SHA256:` followed by base64 and nothing else — a second `SHA256:` (or
/// any `:`) means two fingerprints ran together.
fn is_sha256_fingerprint(field: &str) -> bool {
    field.strip_prefix("SHA256:").is_some_and(|b64| {
        !b64.is_empty() && b64.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    })
}

/// Read and parse the known_hosts file.
///
/// Returns `Err` with `NotFound` when the file doesn't exist (first
/// connection) and for any other I/O error — callers should reject the
/// host key (fail closed) rather than silently downgrading verification.
fn parse_known_hosts(path: &Path) -> std::io::Result<KnownHosts> {
    std::fs::read_to_string(path).map(|contents| parse_known_hosts_contents(&contents))
}

/// Append a new entry to the known_hosts file. Creates the file (and parent
/// directories) if it doesn't exist.
///
/// The entry goes out in **one** write (#521): with `O_APPEND` a single
/// write lands whole, while `writeln!` on an unbuffered file issues one
/// write per piece and two concurrent appends interleave them. Whether the
/// file is new is decided by `create_new`, so the header is written once.
/// A file whose last line lacks a newline gets one first.
fn append_known_hosts_entry(
    path: &Path,
    host_port: &str,
    fingerprint: &str,
) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = format!("{host_port} {fingerprint}\n");
    match std::fs::OpenOptions::new().append(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(format!("{KNOWN_HOSTS_HEADER}\n{line}").as_bytes()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let mut file = std::fs::OpenOptions::new().read(true).append(true).open(path)?;
            let len = file.metadata()?.len();
            let mut last = *b"\n";
            if len > 0 {
                file.seek(SeekFrom::Start(len - 1))?;
                file.read_exact(&mut last)?;
            }
            let payload = if last[0] == b'\n' { line } else { format!("\n{line}") };
            file.write_all(payload.as_bytes())
        }
        Err(e) => Err(e),
    }
}

/// Result of comparing a server key against known_hosts.
#[derive(Debug, PartialEq, Eq)]
enum HostKeyCheck {
    /// Key matches the known entry.
    Match,
    /// Key doesn't match — possible MITM.
    Mismatch,
    /// No entry for this host — first connection.
    New,
}

/// Check a fingerprint against known_hosts entries.
fn check_host_key(
    entries: &HashMap<String, String>,
    host_port: &str,
    fingerprint: &str,
) -> HostKeyCheck {
    match entries.get(host_port) {
        Some(known_fp) if known_fp == fingerprint => HostKeyCheck::Match,
        Some(_) => HostKeyCheck::Mismatch,
        None => HostKeyCheck::New,
    }
}
// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use filar_core::SshAuth;

    /// Integration test (#719): a `direct-tcpip` tunnel reaches a service
    /// that listens on the SSH server's loopback. Inside the container run
    /// `printf 'hello\n' | nc -l -p 7000` (or any line server) first.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222 with a service on its 127.0.0.1:7000"]
    async fn ssh_tunnel_reaches_a_service_behind_the_host() {
        use tokio::io::AsyncReadExt;
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");
        let exec = SshExecutor::connect(&target).await.unwrap();
        let mut tunnel = exec
            .open_tunnel("127.0.0.1", 7000, crate::tunnel::DEFAULT_TUNNEL_OPEN_TIMEOUT)
            .await
            .unwrap();
        let mut line = vec![0u8; 6];
        tunnel.read_exact(&mut line).await.unwrap();
        assert_eq!(line, b"hello\n");
        tunnel.close().await.unwrap();
        // The shell on the same connection is unaffected.
        let echo = exec.session.read().await.run("echo still-here").await.unwrap();
        assert_eq!(echo.stdout.trim(), "still-here");
        exec.close().await.unwrap();
    }

    /// Integration test (#437): `cancel()` really stops a running command
    /// on the host, and the shell stays usable — the next command is not
    /// corrupted by the interrupt.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_cancel_interrupts_the_command_and_keeps_the_shell() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        let session = Arc::new(SshSession::connect(&target).await.unwrap());
        let started = Instant::now();
        let running = tokio::spawn({
            let session = Arc::clone(&session);
            async move { session.run("sleep 30").await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        session.cancel().await.unwrap();
        let interrupted = running.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "the sleep was not interrupted");
        assert_ne!(interrupted.exit_code, Some(0));

        let next = session.run("echo still-here").await.unwrap();
        assert_eq!(next.stdout.trim(), "still-here");
        assert_eq!(next.exit_code, Some(0), "the next command is clean");
        session.close().await.unwrap();
    }

    /// Integration test (#480): log in with a passphrase-protected key file.
    ///
    /// Needs `FILAR_TEST_ENCRYPTED_KEY` (a key the container accepts for
    /// `testuser`) and its passphrase in `SSH_KEY_PASSPHRASE`.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222 and an encrypted test key"]
    async fn ssh_encrypted_key_login_runs_a_command() {
        let key = std::env::var("FILAR_TEST_ENCRYPTED_KEY")
            .expect("set FILAR_TEST_ENCRYPTED_KEY to an encrypted key accepted by the container");
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Key { path: Some(PathBuf::from(key)), passphrase: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        let session = SshSession::connect(&target).await.unwrap();
        let out = session.run("echo via-encrypted-key").await.unwrap();
        assert_eq!(out.stdout.trim(), "via-encrypted-key");
        session.close().await.unwrap();
    }

    /// Integration test (#479): log in with a key held by the SSH agent.
    ///
    /// Needs a running agent (`SSH_AUTH_SOCK`) holding a key that the
    /// container accepts for `testuser`, e.g.
    /// `ssh-copy-id -p 2222 testuser@127.0.0.1 && ssh-add`.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222 and a loaded SSH agent"]
    async fn ssh_agent_login_runs_a_command() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Agent,
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        let session = SshSession::connect(&target).await.unwrap();
        let out = session.run("echo via-agent").await.unwrap();
        assert_eq!(out.stdout.trim(), "via-agent");
        session.close().await.unwrap();
    }

    /// Set SSH_PASSWORD env var, e.g. `set SSH_PASSWORD=testpassword`.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_run_basic() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        let session = SshSession::connect(&target).await.unwrap();
        let result = session.run("echo hi").await.unwrap();
        assert_eq!(result.stdout.trim(), "hi");
        assert_eq!(result.exit_code, Some(0));

        let result = session.run("false").await.unwrap();
        assert_eq!(result.exit_code, Some(1));

        session.close().await.unwrap();
    }

    /// Integration test — verifies shell state preservation.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_state_preservation() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        let session = SshSession::connect(&target).await.unwrap();

        // cd /tmp then pwd → should be /tmp
        session.run("cd /tmp").await.unwrap();
        let result = session.run("pwd").await.unwrap();
        assert_eq!(result.stdout.trim(), "/tmp");

        session.close().await.unwrap();
    }

    /// Integration test — verifies zero-install (no files left on remote).
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_zero_install() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        let session = SshSession::connect(&target).await.unwrap();

        // Count files in home before
        let before = session.run("find ~ -type f | wc -l").await.unwrap();

        // Run some commands
        session.run("echo hello").await.unwrap();
        session.run("ls /tmp").await.unwrap();
        session.run("whoami").await.unwrap();

        // Count files in home after
        let after = session.run("find ~ -type f | wc -l").await.unwrap();

        assert_eq!(before.stdout.trim(), after.stdout.trim(),
            "zero-install violated: file count changed");

        session.close().await.unwrap();
    }

    /// Integration test — verifies stderr capture from a failing command.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_stderr_capture() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        let session = SshSession::connect(&target).await.unwrap();

        // `ls` on a non-existent path writes to stderr and exits non-zero.
        let result = session.run("ls /nonexistent_path_xyz").await.unwrap();

        let code = result.exit_code.expect("expected command to report an exit code");
        assert_ne!(code, 0, "expected non-zero exit code");
        assert!(
            !result.stderr.is_empty(),
            "stderr should not be empty for a failing command"
        );
        assert!(
            result.stderr.contains("No such file or directory"),
            "stderr should contain error message, got: {:?}",
            result.stderr
        );

        session.close().await.unwrap();
    }

    /// Integration test — verifies that cancel() interrupts a long-running
    /// command before its natural completion.
    ///
    /// Expected behaviour:
    /// 1. `run("sleep 30")` is started in a background task.
    /// 2. After 1 second, `cancel()` is called.
    /// 3. `run()` should return quickly (well under 30 seconds) — either
    ///    with an error (timeout) or with a non-zero exit code (SIGINT = 130).
    /// 4. The shell remains usable: a subsequent `run("echo ok")` returns
    ///    `ok` with exit code 0 (thanks to resync).
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_cancel_interrupts_long_command() {
        let target = SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        let session = Arc::new(SshSession::connect(&target).await.unwrap());

        // Spawn the long-running command in a separate task.
        let session_clone = session.clone();
        let run_task = tokio::spawn(async move {
            session_clone.run("sleep 30").await
        });

        // Give the command a moment to start, then cancel.
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::time::timeout(Duration::from_secs(2), session.cancel())
            .await
            .expect("cancel() blocked")
            .unwrap();

        // The command should return quickly (well under 30 seconds).
        let start = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(15), run_task)
            .await
            .expect("cancel did not interrupt the command in time");
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(15),
            "cancel took too long: {elapsed:?}"
        );

        // The result should be either an error (timeout/channel) or a
        // non-zero exit code (SIGINT = 130). A `Some(0)` means the command
        // was NOT interrupted — that's a failure.
        if let Ok(Ok(r)) = result {
            assert_ne!(
                r.exit_code,
                Some(0),
                "expected non-zero exit code after cancel, got: {:?}",
                r.exit_code
            );
        }

        // Verify the shell is still usable after cancel.
        let result = session.run("echo ok").await.unwrap();
        assert_eq!(result.stdout.trim(), "ok");
        assert_eq!(result.exit_code, Some(0));

        session.close().await.unwrap();
    }

    // ── known_hosts unit tests ───────────────────────────────────────

    #[test]
    fn known_hosts_parse_contents() {
        let contents = "# filar known_hosts\n127.0.0.1:2222 SHA256:abc123\n10.0.0.5:22 SHA256:def456\n\n# comment line\n";
        let entries = parse_known_hosts_contents(contents).entries;
        assert_eq!(
            entries.get("127.0.0.1:2222"),
            Some(&"SHA256:abc123".to_string())
        );
        assert_eq!(
            entries.get("10.0.0.5:22"),
            Some(&"SHA256:def456".to_string())
        );
        assert!(!entries.contains_key("unknown:22"));
    }

    /// A fresh path for a known_hosts file in a test.
    fn temp_known_hosts(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("filar_kh_{name}_{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// #521: concurrent appends land as whole lines, with one header.
    #[test]
    fn concurrent_appends_never_interleave() {
        let path = temp_known_hosts("append");
        let threads: Vec<_> = (0..32)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    append_known_hosts_entry(&path, &format!("10.0.0.{i}:22"), &format!("SHA256:key{i}AAAA"))
                        .unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let contents = std::fs::read_to_string(&path).unwrap();
        let known = parse_known_hosts_contents(&contents);
        assert!(known.damaged.is_empty(), "{contents}");
        assert_eq!(known.entries.len(), 32, "{contents}");
        assert_eq!(contents.matches(KNOWN_HOSTS_HEADER).count(), 1, "{contents}");
        let _ = std::fs::remove_file(&path);
    }

    /// #521: two first connections to one host with different keys — one
    /// key is trusted and recorded, the other is a mismatch.
    #[test]
    fn concurrent_first_sights_of_one_host_trust_one_key() {
        let path = temp_known_hosts("tofu");
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    verify_host_key(&path, "10.0.0.1:22", &format!("SHA256:key{i}AAAA"), HostKeyPolicy::Tofu)
                })
            })
            .collect();
        let trusted = threads.into_iter().map(|t| t.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(trusted, 1);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.matches("10.0.0.1:22").count(), 1, "{contents}");
        let _ = std::fs::remove_file(&path);
    }

    /// #521: the line from the bug report is damaged, not a host — and
    /// while it is there no new host is trusted on first sight.
    #[test]
    fn a_glued_line_is_damaged_and_blocks_trust_on_first_sight() {
        let path = temp_known_hosts("glued");
        std::fs::write(
            &path,
            format!(
                "{KNOWN_HOSTS_HEADER}\nweb:22 SHA256:goodAAAA\n\
                 127.0.0.1:2222127.0.0.1:2221  SHA256:vdyoLFdoSHA256:vdyoLFdo\n"
            ),
        )
        .unwrap();
        let known = parse_known_hosts(&path).unwrap();
        assert_eq!(known.damaged, [3]);
        assert_eq!(known.entries.len(), 1);

        assert!(!verify_host_key(&path, "127.0.0.1:2221", "SHA256:vdyoLFdo", HostKeyPolicy::Tofu));
        assert!(!verify_host_key(&path, "other:22", "SHA256:xAAA", HostKeyPolicy::Tofu));
        assert!(verify_host_key(&path, "web:22", "SHA256:goodAAAA", HostKeyPolicy::Tofu), "intact entries still match");
        assert!(!verify_host_key(&path, "web:22", "SHA256:evilAAAA", HostKeyPolicy::Tofu));
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(!contents.contains("other:22"), "nothing was recorded: {contents}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn malformed_lines_are_damaged() {
        let known = parse_known_hosts_contents(
            "# c\n\nh:22 SHA256:abc+/=\nh SHA256:abc\nh:x SHA256:abc\nh:22 MD5:aa\nh:22 SHA256:a b\nh:22\n",
        );
        assert_eq!(known.entries.len(), 1);
        assert_eq!(known.damaged, [4, 5, 6, 7, 8]);
    }

    /// A file whose last line has no newline does not swallow the next entry.
    #[test]
    fn appending_after_a_line_without_newline() {
        let path = temp_known_hosts("nonl");
        std::fs::write(&path, "a:22 SHA256:aaaa").unwrap();
        append_known_hosts_entry(&path, "b:22", "SHA256:bbbb").unwrap();
        let known = parse_known_hosts(&path).unwrap();
        assert!(known.damaged.is_empty());
        assert_eq!(known.entries.len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn known_hosts_append_and_read() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "filar_test_known_hosts_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        append_known_hosts_entry(&path, "host1:22", "SHA256:aaa").unwrap();
        append_known_hosts_entry(&path, "host2:22", "SHA256:bbb").unwrap();

        let entries = parse_known_hosts(&path).unwrap().entries;
        assert_eq!(
            entries.get("host1:22"),
            Some(&"SHA256:aaa".to_string())
        );
        assert_eq!(
            entries.get("host2:22"),
            Some(&"SHA256:bbb".to_string())
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn host_key_check_match() {
        let mut entries = HashMap::new();
        entries.insert("127.0.0.1:2222".to_string(), "SHA256:abc".to_string());
        assert_eq!(
            check_host_key(&entries, "127.0.0.1:2222", "SHA256:abc"),
            HostKeyCheck::Match
        );
    }

    #[test]
    fn host_key_check_mismatch() {
        let mut entries = HashMap::new();
        entries.insert("127.0.0.1:2222".to_string(), "SHA256:abc".to_string());
        assert_eq!(
            check_host_key(&entries, "127.0.0.1:2222", "SHA256:xyz"),
            HostKeyCheck::Mismatch
        );
    }

    #[test]
    fn host_key_check_new() {
        let entries: HashMap<String, String> = HashMap::new();
        assert_eq!(
            check_host_key(&entries, "127.0.0.1:2222", "SHA256:abc"),
            HostKeyCheck::New
        );
    }

    // ── transport config ─────────────────────────────────────────────

    #[test]
    fn transport_config_defaults() {
        let cfg = SshTransportConfig::default();
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(20)));
        assert_eq!(cfg.keepalive_max, 3);
        assert!(cfg.auto_reconnect);
        assert_eq!(
            cfg.command_timeout,
            Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS)
        );
        assert_eq!(cfg.command_timeout, Duration::from_secs(300));
    }

    #[test]
    fn connection_lost_is_classified() {
        // Pre-dispatch failures use the typed variant so the executor knows a
        // silent retry is safe; `is_connection_lost` recognises it.
        let e = CoreError::ConnectionLost("ssh channel task closed".into());
        assert!(crate::is_connection_lost(&e));
        assert!(matches!(e, CoreError::ConnectionLost(_)));
    }

    // ── SSH password resolution (issue #61) ──────────────────────────

    #[test]
    fn ssh_password_from_provider_without_env() {
        // A caller-supplied provider (bot/FFI/tests) resolves SSH_PASSWORD
        // without touching the environment — the transport never reads env.
        let provider = filar_core::StaticSecretProvider::new();
        provider.insert("SSH_PASSWORD", "s3cret");
        let pw = resolve_ssh_password(&None, &provider).unwrap();
        assert_eq!(pw, "s3cret");
    }

    #[test]
    fn ssh_password_explicit_wins_over_provider() {
        // An explicit password on the target takes precedence over the provider.
        let provider = filar_core::StaticSecretProvider::new();
        provider.insert("SSH_PASSWORD", "from-provider");
        let pw = resolve_ssh_password(&Some("explicit".into()), &provider).unwrap();
        assert_eq!(pw, "explicit");
    }

    #[test]
    fn ssh_password_missing_mentions_provider_and_explicit() {
        // Error text must guide external consumers: mention both the explicit
        // password path and the SecretProvider.
        let provider = filar_core::StaticSecretProvider::new();
        let err = resolve_ssh_password(&None, &provider).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("SshAuth::Password"), "should mention explicit password: {msg}");
        assert!(msg.contains("SecretProvider"), "should mention the provider: {msg}");
        assert!(msg.contains("SSH_PASSWORD"), "should mention the secret name: {msg}");
    }

    // ── forced reconnect after marker timeouts (#684) ────────────────

    #[test]
    fn marker_timeout_is_detected_by_its_message() {
        let timeout = CoreError::Other("timeout waiting for command marker `__FILAR_req_1`".into());
        assert!(is_marker_timeout(&timeout));
        // The resync-failed variant is still a marker timeout at heart.
        let unusable = CoreError::Other(format!(
            "timeout waiting for command marker `__FILAR_req_2` ({RESYNC_FAILED_NOTE})"
        ));
        assert!(is_marker_timeout(&unusable));
        assert!(is_session_unusable(&unusable));
        assert!(!is_session_unusable(&timeout));
        // Other failures are not marker timeouts.
        assert!(!is_marker_timeout(&CoreError::ConnectionLost("x".into())));
        assert!(!is_marker_timeout(&CoreError::Other("channel closed".into())));
    }

    #[test]
    fn forced_reconnect_needs_a_streak_or_a_dead_channel() {
        // One slow command is not a reason.
        assert!(!needs_forced_reconnect(1, false, true));
        // The second consecutive timeout is.
        assert!(needs_forced_reconnect(2, false, true));
        assert!(needs_forced_reconnect(5, false, true));
        // A failed resync proves the channel dead on its own.
        assert!(needs_forced_reconnect(1, true, true));
        // auto_reconnect off — never.
        assert!(!needs_forced_reconnect(3, true, false));
    }

    #[test]
    fn retry_after_forced_reconnect_is_read_only_only() {
        // The decision uses the read-only allowlist: reads may be retried,
        // anything else must come back to the user instead.
        assert!(crate::readonly::check_read_only("ls -la /var/log").is_ok());
        assert!(crate::readonly::check_read_only("systemctl restart nginx").is_err());
        assert!(crate::readonly::check_read_only("touch /tmp/x").is_err());
    }

    #[test]
    fn a_replacement_session_resets_the_streak_and_only_a_retry_timeout_counts() {
        // Regression (#687 review): an earlier timeout must not survive
        // the pre-dispatch reconnect — otherwise a later, unrelated
        // timeout would reach the forced-reconnect threshold. The swap
        // resets the streak; the retry only ADDS this delta.
        let timeout: Result<CommandResult> =
            Err(CoreError::Other("timeout waiting for command marker `x`".into()));
        assert_eq!(retry_streak_delta(&timeout), 1);

        let ok: Result<CommandResult> = Ok(CommandResult {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(0),
            duration: Duration::from_millis(1),
            cwd: None,
        });
        assert_eq!(retry_streak_delta(&ok), 0);

        // A non-timeout retry error: the streak is clean, so the next
        // timeout counts as ONE and does not force a reconnect.
        let lost: Result<CommandResult> = Err(CoreError::ConnectionLost("gone".into()));
        assert_eq!(retry_streak_delta(&lost), 0);
        assert!(!needs_forced_reconnect(1, false, true));
    }

    // ── reconnect integration tests (require Docker sshd) ────────────
    //
    // These drive `SshExecutor` against a real container and toggle it with
    // `docker stop`/`docker start`. The container name defaults to
    // `filar-sshd` and can be overridden with `FILAR_TEST_SSHD_CONTAINER`.

    #[cfg(test)]
    fn test_target() -> SshTarget {
        SshTarget {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: 2222,
            user: "testuser".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: HostKeyPolicy::Tofu,
            tags: Vec::new(),
        }
    }

    #[cfg(test)]
    fn docker(args: &[&str]) {
        let container = std::env::var("FILAR_TEST_SSHD_CONTAINER")
            .unwrap_or_else(|_| "filar-sshd".to_string());
        let mut full = Vec::with_capacity(args.len() + 1);
        full.extend_from_slice(args);
        full.push(container.as_str());
        let status = std::process::Command::new("docker")
            .args(&full)
            .status()
            .expect("failed to invoke docker");
        assert!(status.success(), "docker {args:?} failed");
    }

    /// Killing the container between commands yields a clear error on the next
    /// command; restarting it and issuing another command reconnects silently
    /// and succeeds. Verifies the `reconnected` notice is emitted (visible in
    /// logs / chat via the WARN→System mirror — checked manually).
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_reconnect_after_container_restart() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let exec = SshExecutor::connect(&test_target()).await.unwrap();

        // Baseline: works.
        let r = exec.run("echo alive").await.unwrap();
        assert_eq!(r.stdout.trim(), "alive");

        // Kill the container — the session dies.
        docker(&["stop"]);
        // Give russh a moment to notice the dropped socket so the next command
        // hits the pre-dispatch (ConnectionLost) path. Auto-reconnect will try
        // once, fail (container down), and surface a clear error.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let down = exec.run("echo nope").await;
        assert!(down.is_err(), "expected an error while container is down");

        // Bring it back and let sshd come up.
        docker(&["start"]);
        tokio::time::sleep(Duration::from_secs(3)).await;

        // Next command should reconnect silently and succeed.
        let r = exec.run("echo back").await.unwrap();
        assert_eq!(r.stdout.trim(), "back");

        exec.close().await.unwrap();
    }

    /// A command that has already been dispatched must never be auto-retried.
    /// Killing the container *while* a long command runs surfaces an error
    /// rather than silently re-running it after reconnect.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_dispatched_command_not_retried() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let exec = Arc::new(SshExecutor::connect(&test_target()).await.unwrap());

        let exec2 = exec.clone();
        let handle = tokio::spawn(async move {
            // Long-running command: it is dispatched before the container dies.
            exec2.run("sleep 30 && echo done").await
        });

        tokio::time::sleep(Duration::from_secs(2)).await;
        docker(&["restart"]);

        let result = handle.await.unwrap();
        // The dispatched command must error out (channel closed after dispatch),
        // NOT silently reconnect and re-run `sleep 30 && echo done`.
        assert!(
            result.is_err() || result.as_ref().unwrap().exit_code != Some(0),
            "dispatched command should not have completed successfully after reconnect: {result:?}"
        );

        exec.close().await.unwrap();
    }

    /// Two marker timeouts in a row force a reconnect (#684): each command
    /// outlives its timeout on a healthy shell, the streak swaps in a fresh
    /// session — observable as a new remote shell PID — and the session
    /// works right away instead of cascading the same marker error.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_marker_timeout_streak_forces_reconnect() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let cfg = SshTransportConfig::default().with_command_timeout(Duration::from_secs(2));
        let exec = SshExecutor::connect_with_config(&test_target(), cfg)
            .await
            .unwrap();

        let pid_before = exec.session.read().await.shell_pid;
        assert!(pid_before.is_some(), "the docker shell reports its PID");

        // Set a non-default working directory: after the forced reconnect
        // the fresh shell must be put back into it (#687 review).
        let r = exec.run("cd /tmp && pwd").await.unwrap();
        assert_eq!(r.stdout.trim(), "/tmp");

        // Two commands that outlive the 2s timeout → a streak of two marker
        // timeouts → forced reconnect.
        let first = exec.run("sleep 10").await;
        assert!(first.is_err(), "the sleep must outlive the 2s timeout");
        let second = exec.run("sleep 10").await;
        assert!(second.is_err(), "the second sleep must outlive the 2s timeout");

        let pid_after = exec.session.read().await.shell_pid;
        assert!(pid_after.is_some(), "the fresh session reports its shell PID");
        assert_ne!(
            pid_before, pid_after,
            "the timeout streak must have swapped in a fresh session"
        );

        // No cascade: the next command just works — and it works from the
        // restored working directory, not the login one.
        let r = exec.run("echo ok").await.unwrap();
        assert_eq!(r.stdout.trim(), "ok");
        let r = exec.run("pwd").await.unwrap();
        assert_eq!(r.stdout.trim(), "/tmp", "the fresh session must restore the cwd");

        exec.close().await.unwrap();
    }

    /// If the stored working directory is gone, the reconnect must not
    /// install a shell that still sits in the login directory (#687
    /// review): the reconnect fails, the unrestored session is discarded
    /// before it ever becomes visible, the stale cwd is forgotten so the
    /// next reconnect is not poisoned by the same dead path, and the
    /// executor then recovers into an honest login-directory shell.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_failed_cwd_restore_does_not_install_unrestored_session() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let exec = SshExecutor::connect(&test_target()).await.unwrap();

        // Work from a directory we then delete: the client-side cwd state
        // points at a path the next fresh shell cannot enter.
        let r = exec
            .run("mkdir -p /tmp/filar-deleted-cwd && cd /tmp/filar-deleted-cwd && pwd")
            .await
            .unwrap();
        assert_eq!(r.stdout.trim(), "/tmp/filar-deleted-cwd");
        exec.run("rmdir /tmp/filar-deleted-cwd").await.unwrap();
        let pid_before = exec.session.read().await.shell_pid;

        // Kill the connection so the next command triggers the silent
        // reconnect — which must fail at the cwd-restore step.
        docker(&["restart"]);
        tokio::time::sleep(Duration::from_secs(3)).await;

        let failed = exec.run("echo after-restart").await;
        assert!(
            failed.is_err(),
            "a reconnect that cannot restore the cwd must fail, not run from the login directory"
        );

        // The unrestored fresh session was never installed…
        let pid_after = exec.session.read().await.shell_pid;
        assert_eq!(
            pid_before, pid_after,
            "a session whose cwd could not be restored must not be installed"
        );
        // …and the stale cwd is forgotten instead of poisoning every next
        // reconnect or making `current_cwd()` report a directory no shell
        // is in.
        assert_eq!(exec.current_cwd().await, None);

        // The next command reconnects into an honest login-directory
        // shell — no stale path, no silent wrong-directory retry.
        let r = exec.run("pwd").await.unwrap();
        assert_ne!(r.stdout.trim(), "/tmp/filar-deleted-cwd");
        assert_eq!(
            exec.current_cwd().await.as_deref(),
            Some(r.stdout.trim()),
            "after recovery the reported cwd matches the shell's real cwd"
        );

        exec.close().await.unwrap();
    }

    /// A relative `set_cwd` must not land in `last_cwd` (#687 review):
    /// the reported cwd stays the last confirmed directory until the
    /// marker of the command that applies the selection reports the
    /// real one — a reconnect can never restore `..` from the login
    /// directory.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_relative_set_cwd_is_not_reported_as_the_cwd() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let exec = SshExecutor::connect(&test_target()).await.unwrap();

        exec.run("mkdir -p /tmp/filar-rel-cwd && cd /tmp/filar-rel-cwd")
            .await
            .unwrap();
        exec.set_cwd("..").await.unwrap();
        assert_eq!(
            exec.current_cwd().await.as_deref(),
            Some("/tmp/filar-rel-cwd"),
            "a relative selection must not replace the confirmed cwd"
        );

        // The selection still applies — once, on the next command — and
        // the marker then reports the real directory.
        let r = exec.run("pwd").await.unwrap();
        assert_eq!(r.stdout.trim(), "/tmp");
        assert_eq!(exec.current_cwd().await.as_deref(), Some("/tmp"));

        exec.close().await.unwrap();
    }

    /// `restore_cwd_on` runs `cd` for exactly the requested target
    /// (#687 review).
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_restore_applies_the_captured_target_not_the_state() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let exec = SshExecutor::connect(&test_target()).await.unwrap();

        exec.run("mkdir -p /tmp/filar-snap-a /tmp/filar-snap-b && cd /tmp/filar-snap-a")
            .await
            .unwrap();

        let fresh = SshSession::connect_with_config_and_provider(
            &exec.target,
            &exec.config,
            &*exec.secrets,
        )
        .await
        .unwrap();

        // The stored state says /a — but this attempt captured /b: the
        // fresh shell must go to /b, exactly once.
        exec.restore_cwd_on(&fresh, &Some("/tmp/filar-snap-b".to_string()))
            .await
            .unwrap();
        let r = fresh.run("pwd").await.unwrap();
        assert_eq!(r.stdout.trim(), "/tmp/filar-snap-b");

        exec.close().await.unwrap();
    }

    /// Forced-reconnect attempts whose cwd restore keeps failing must
    /// still forget the stale path once the attempts run out (#687
    /// review): the dead directory must not poison every later
    /// reconnect, and the executor recovers into an honest state.
    #[tokio::test]
    #[ignore = "requires Docker sshd container on port 2222"]
    async fn ssh_forced_reconnect_with_unrestorable_cwd_forgets_it() {
        std::env::var("SSH_PASSWORD")
            .expect("set SSH_PASSWORD to run ignored SSH integration tests");

        use crate::CommandExecutor;
        let cfg = SshTransportConfig::default().with_command_timeout(Duration::from_secs(2));
        let exec = SshExecutor::connect_with_config(&test_target(), cfg)
            .await
            .unwrap();

        // Stored cwd points at a directory the next fresh shell cannot
        // enter.
        exec.run("mkdir -p /tmp/filar-stuck-cwd && cd /tmp/filar-stuck-cwd")
            .await
            .unwrap();
        exec.run("rmdir /tmp/filar-stuck-cwd").await.unwrap();

        // Two commands outliving the 2s timeout reach the forced-reconnect
        // threshold — one is not enough, because the cancelled sleep lets
        // the post-timeout resync succeed (#687 review). Every reconnect
        // attempt then dies on the cwd restore.
        let first = exec.run("sleep 10").await;
        assert!(first.is_err(), "the first sleep must outlive the 2s timeout");
        let second = exec.run("sleep 10").await;
        assert!(second.is_err(), "the second sleep must outlive the 2s timeout");
        assert_eq!(
            exec.current_cwd().await,
            None,
            "after the attempts run out the unrestorable cwd must be forgotten"
        );

        // The executor recovers: with the old shell gone, the next
        // command reconnects into an honest login-directory shell
        // instead of failing on the dead path again.
        docker(&["restart"]);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let r = exec.run("pwd").await.unwrap();
        assert_ne!(r.stdout.trim(), "/tmp/filar-stuck-cwd");
        assert_eq!(exec.current_cwd().await.as_deref(), Some(r.stdout.trim()));

        exec.close().await.unwrap();
    }
}
