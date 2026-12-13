//! Prompt-driven SSH executor for network devices (#712).
//!
//! Network gear (Cisco, Juniper, MikroTik, …) is not a POSIX shell: the
//! marker protocol of [`crate::ssh`] (`printf` with `$?` and `$PWD`) does not
//! work there. [`PromptExecutor`] instead opens an SSH channel **with a PTY**
//! and an interactive shell, writes a command line and reads the output until
//! the device prints its prompt again. A pager prompt (`--More--`, `(END)`)
//! met on the way is answered with "continue". Nothing is written to the
//! device's storage (invariant 1): the optional setup commands of a profile
//! (such as `terminal length 0`) change only the current session.
//!
//! Everything vendor-specific — prompt patterns, pager prompts, setup
//! commands, error lines — lives in a [`PromptProfile`]; the executor itself
//! knows no vendor, and the agent sees just another [`CommandExecutor`].
//!
//! There is no exit code on such a device: [`CommandResult::exit_code`] is
//! always `None`, and output lines that match the profile's error patterns
//! (for example `% Invalid input detected`) are copied to
//! [`CommandResult::stderr`] so a caller can tell a failed command from a
//! successful one.
//!
//! Host keys are verified exactly as for [`crate::SshExecutor`]: the
//! connection goes through the same `connect_authenticated` path.
//!
//! [`CommandExecutor`]: crate::CommandExecutor

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use regex::Regex;
use russh::client::Handle;
use russh::{ChannelMsg, Disconnect};
use tokio::sync::{mpsc, watch, Mutex};
use tracing::{debug, info, warn};

use filar_core::{CoreError, Result, SecretProvider, SshTarget};

use crate::ssh::{connect_authenticated, SshHandler, SshTransportConfig};
use crate::{CommandResult, StreamEvent};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// How long to wait for the first prompt after the shell opens (banner and
/// MOTD come first).
const INITIAL_PROMPT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the device gets to return to its prompt after an interrupt,
/// whether sent by [`PromptExecutor::cancel`] or after a timeout. Past it the
/// session is dropped and the next command reconnects.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);

/// Width of the PTY. Wide, so devices that wrap long lines at the terminal
/// width do not split output lines (512 is the Cisco maximum).
const PTY_COLUMNS: u32 = 511;

/// Height of the PTY. Devices that page by terminal height still page; the
/// pager is answered automatically.
const PTY_ROWS: u32 = 24;

/// Terminal type of the PTY: the conventional choice for network devices,
/// which keeps colour and cursor sequences to a minimum.
const PTY_TERM: &str = "vt100";

/// Appended to an error when the device did not return to its prompt after
/// an interrupt and the session was dropped.
const SESSION_DROPPED_NOTE: &str =
    "the device did not return to its prompt; the session was closed and the next command reconnects";

// ---------------------------------------------------------------------------
// Profile
// ---------------------------------------------------------------------------

/// How to talk to one kind of network device: its prompt, its pager and how
/// it reports errors. Vendor profiles (Cisco, Juniper, MikroTik) are built
/// on top of this type; [`PromptProfile::generic`] fits most CLIs.
///
/// Patterns are regular expressions ([`regex`] syntax).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptProfile {
    /// Short name for logs and error messages (e.g. `"cisco-ios"`).
    pub name: String,
    /// The device prompt. Matched against the last, unterminated line of
    /// output; any match ends the command. Anchor them (`^…$`).
    pub prompt_patterns: Vec<String>,
    /// Pager prompts (`--More--`, `(END)`), matched against the last,
    /// unterminated line. A match is removed from the output and answered
    /// with [`pager_continue`](Self::pager_continue).
    pub pager_patterns: Vec<String>,
    /// Sent to continue past a pager prompt (usually a space).
    pub pager_continue: String,
    /// Sent to leave a pager when the command is being interrupted
    /// (usually `q`).
    pub pager_quit: String,
    /// Commands run once after connecting, before the first user command —
    /// typically to turn the pager off for this session
    /// (`terminal length 0`). They must not change the device's stored
    /// configuration.
    pub setup_commands: Vec<String>,
    /// Output lines that mean the command failed (e.g. `^% Invalid input`).
    /// Matching lines are copied to [`CommandResult::stderr`].
    pub error_patterns: Vec<String>,
    /// Bytes sent to interrupt a running command (usually Ctrl-C, `\x03`).
    pub interrupt: String,
    /// Line ending written after each command (usually `\n`).
    pub line_ending: String,
}

impl PromptProfile {
    /// A profile that fits most network CLIs: a prompt of a host name
    /// followed by `>`, `#`, `$` or `%`, the usual `--More--` / `(END)`
    /// pagers, errors starting with `%`, `error:` or `syntax error`, and
    /// no setup commands.
    pub fn generic() -> Self {
        Self {
            name: "generic".into(),
            prompt_patterns: vec![r"^[\w.@:/()~\[\]-]+ ?[>#$%] ?$".into()],
            pager_patterns: vec![
                r"-+ ?\(?[Mm]ore\b.*-+ ?$".into(),
                r"^\(END\) ?$".into(),
            ],
            pager_continue: " ".into(),
            pager_quit: "q".into(),
            setup_commands: Vec::new(),
            error_patterns: vec![
                r"^% ".into(),
                r"(?i)^error:".into(),
                r"(?i)^syntax error".into(),
            ],
            interrupt: "\u{3}".into(),
            line_ending: "\n".into(),
        }
    }

    /// Check the profile: at least one prompt pattern, every pattern a valid
    /// regular expression, a non-empty interrupt and line ending.
    pub fn validate(&self) -> Result<()> {
        self.compile().map(|_| ())
    }

    /// Compile the patterns once for the executor.
    fn compile(&self) -> Result<CompiledProfile> {
        if self.prompt_patterns.is_empty() {
            return Err(CoreError::Config(format!(
                "network profile `{}` has no prompt patterns",
                self.name
            )));
        }
        if self.interrupt.is_empty() {
            return Err(CoreError::Config(format!(
                "network profile `{}` has an empty interrupt sequence",
                self.name
            )));
        }
        if self.line_ending.is_empty() {
            return Err(CoreError::Config(format!(
                "network profile `{}` has an empty line ending",
                self.name
            )));
        }
        let compile = |kind: &str, patterns: &[String]| -> Result<Vec<Regex>> {
            patterns
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    Regex::new(p).map_err(|e| {
                        CoreError::Config(format!(
                            "network profile `{}`: {kind} pattern #{} is not a valid regex: {e}",
                            self.name,
                            i + 1
                        ))
                    })
                })
                .collect()
        };
        Ok(CompiledProfile {
            name: self.name.clone(),
            prompts: compile("prompt", &self.prompt_patterns)?,
            pagers: compile("pager", &self.pager_patterns)?,
            errors: compile("error", &self.error_patterns)?,
            pager_continue: self.pager_continue.clone(),
            pager_quit: self.pager_quit.clone(),
            setup_commands: self.setup_commands.clone(),
            interrupt: self.interrupt.clone(),
            line_ending: self.line_ending.clone(),
        })
    }
}

/// A [`PromptProfile`] with its patterns compiled.
#[derive(Debug)]
struct CompiledProfile {
    name: String,
    prompts: Vec<Regex>,
    pagers: Vec<Regex>,
    errors: Vec<Regex>,
    pager_continue: String,
    pager_quit: String,
    setup_commands: Vec<String>,
    interrupt: String,
    line_ending: String,
}

impl CompiledProfile {
    fn is_prompt(&self, line: &str) -> bool {
        self.prompts.iter().any(|r| r.is_match(line))
    }

    fn is_pager(&self, line: &str) -> bool {
        self.pagers.iter().any(|r| r.is_match(line))
    }

    fn is_error(&self, line: &str) -> bool {
        self.errors.iter().any(|r| r.is_match(line))
    }
}

// ---------------------------------------------------------------------------
// Terminal output cleaning
// ---------------------------------------------------------------------------

/// Turns raw PTY bytes into plain text: escape sequences dropped, `\r`
/// dropped, backspace erasing the previous character of the current line,
/// other control characters dropped. A sequence or UTF-8 character split
/// across chunks is held back until the rest arrives.
#[derive(Debug, Default)]
struct Cleaner {
    /// Bytes held back from the previous chunk (an unfinished escape
    /// sequence or UTF-8 character).
    pending: Vec<u8>,
}

impl Cleaner {
    /// Feed `chunk` and append the resulting text to `out`.
    fn feed(&mut self, chunk: &[u8], out: &mut String) {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);

        // Pass 1: drop escape sequences; hold back an unfinished one.
        let mut plain = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b != 0x1b {
                plain.push(b);
                i += 1;
                continue;
            }
            match escape_len(&bytes[i..]) {
                Some(len) => i += len,
                None => {
                    self.pending = bytes[i..].to_vec();
                    break;
                }
            }
        }

        // Pass 2: decode UTF-8; hold back an unfinished trailing character
        // (in front of any held-back escape).
        let text = match std::str::from_utf8(&plain) {
            Ok(s) => s.to_string(),
            Err(e) if e.error_len().is_none() => {
                let valid = e.valid_up_to();
                let mut tail = plain[valid..].to_vec();
                tail.extend_from_slice(&self.pending);
                self.pending = tail;
                String::from_utf8_lossy(&plain[..valid]).into_owned()
            }
            Err(_) => String::from_utf8_lossy(&plain).into_owned(),
        };

        // Pass 3: line discipline.
        for c in text.chars() {
            match c {
                '\n' | '\t' => out.push(c),
                '\u{8}' => {
                    if out.chars().next_back().is_some_and(|last| last != '\n') {
                        out.pop();
                    }
                }
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
    }
}

/// Length of the escape sequence at the start of `bytes` (which starts with
/// ESC), or `None` when it is not finished yet.
fn escape_len(bytes: &[u8]) -> Option<usize> {
    let next = *bytes.get(1)?;
    match next {
        // CSI: parameters, then a final byte in 0x40..=0x7e.
        b'[' => bytes[2..]
            .iter()
            .position(|b| (0x40..=0x7e).contains(b))
            .map(|p| p + 3),
        // OSC: until BEL or ESC \.
        b']' => {
            let body = &bytes[2..];
            for (p, &b) in body.iter().enumerate() {
                if b == 0x07 {
                    return Some(p + 3);
                }
                if b == 0x1b {
                    return match body.get(p + 1) {
                        Some(b'\\') => Some(p + 4),
                        Some(_) => Some(p + 3),
                        None => None,
                    };
                }
            }
            None
        }
        // Character-set selection and similar: ESC, intermediate, final.
        b'(' | b')' | b'#' => bytes.get(2).map(|_| 3),
        // Any other two-byte sequence (ESC =, ESC >, ESC 7, …).
        _ => Some(2),
    }
}

/// Text after the last `\n` of `text` (the unterminated line).
fn last_line(text: &str) -> &str {
    match text.rfind('\n') {
        Some(p) => &text[p + 1..],
        None => text,
    }
}

// ---------------------------------------------------------------------------
// Link: the byte pipe to the device
// ---------------------------------------------------------------------------

/// An event from the device side of the link.
#[derive(Debug)]
pub(crate) enum NetEvent {
    /// Bytes the device printed (stdout and stderr are merged by the PTY).
    Data(Vec<u8>),
    /// The channel or connection is gone.
    Closed,
}

/// One live connection to a device: bytes go out through `writer`, events
/// come in through `events`. For SSH, a task bridging the russh channel sits
/// behind these; tests put a scripted device there.
pub(crate) struct NetLink {
    pub(crate) writer: mpsc::Sender<Vec<u8>>,
    pub(crate) events: mpsc::UnboundedReceiver<NetEvent>,
    /// The SSH connection, to disconnect on close. `None` for test links.
    pub(crate) handle: Option<Handle<SshHandler>>,
    /// Tells the bridge task that a coming closure is intentional.
    pub(crate) shutdown: Arc<AtomicBool>,
}

/// Opens a [`NetLink`]: SSH with a PTY in production, a scripted device in
/// tests. The executor calls it on first use and to reconnect.
#[async_trait::async_trait]
pub(crate) trait NetConnector: Send + Sync {
    /// Open a new link to the device.
    async fn connect(&self) -> Result<NetLink>;
}

/// The production connector: SSH with host-key verification, a PTY and an
/// interactive shell.
struct SshNetConnector {
    target: SshTarget,
    cfg: SshTransportConfig,
    secrets: Arc<dyn SecretProvider>,
}

#[async_trait::async_trait]
impl NetConnector for SshNetConnector {
    async fn connect(&self) -> Result<NetLink> {
        let handle = connect_authenticated(&self.target, &self.cfg, self.secrets.as_ref()).await?;
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|e| CoreError::Other(format!("failed to open channel: {e}")))?;
        channel
            .request_pty(true, PTY_TERM, PTY_COLUMNS, PTY_ROWS, 0, 0, &[])
            .await
            .map_err(|e| CoreError::Other(format!("failed to request a PTY: {e}")))?;
        channel
            .request_shell(true)
            .await
            .map_err(|e| CoreError::Other(format!("failed to request shell: {e}")))?;

        let (writer, write_rx) = mpsc::channel::<Vec<u8>>(16);
        let (event_tx, events) = mpsc::unbounded_channel::<NetEvent>();
        let shutdown = Arc::new(AtomicBool::new(false));
        tokio::spawn(bridge_task(channel, write_rx, event_tx, shutdown.clone()));
        info!(host = %self.target.host, port = self.target.port, "network device shell opened (PTY)");
        Ok(NetLink {
            writer,
            events,
            handle: Some(handle),
            shutdown,
        })
    }
}

/// Sole owner of the russh channel: writes what comes from `write_rx`,
/// forwards what the device prints to `event_tx`.
async fn bridge_task(
    mut channel: russh::Channel<russh::client::Msg>,
    mut write_rx: mpsc::Receiver<Vec<u8>>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
    shutdown: Arc<AtomicBool>,
) {
    loop {
        tokio::select! {
            data = write_rx.recv() => match data {
                Some(data) => {
                    if let Err(e) = channel.data(&data[..]).await {
                        warn!(error = %e, "network device: failed to write to channel");
                        let _ = event_tx.send(NetEvent::Closed);
                        break;
                    }
                }
                None => break,
            },
            msg = channel.wait() => match msg {
                // With a PTY the server merges stderr into the data stream;
                // extended data, if any, is output all the same.
                Some(ChannelMsg::Data { ref data }) | Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                    if event_tx.send(NetEvent::Data(data.to_vec())).is_err() {
                        break;
                    }
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                    if shutdown.load(Ordering::Relaxed) {
                        info!("network device: channel closed (shutdown)");
                    } else {
                        warn!("network device: channel closed unexpectedly");
                    }
                    let _ = event_tx.send(NetEvent::Closed);
                    break;
                }
                _ => {}
            },
        }
    }
    debug!("network device bridge task exited");
}

// ---------------------------------------------------------------------------
// Session: one link plus the prompt protocol
// ---------------------------------------------------------------------------

/// How a read until the prompt ended.
enum ReadEnd {
    /// The prompt came back.
    Prompt,
    /// The deadline passed.
    Timeout,
    /// The link closed.
    Closed,
    /// A cancel was requested (only reported when the caller watches for
    /// it); the interrupt has already been sent.
    Cancelled,
}

/// Collected text of one command and where its lines stand.
struct Collected {
    /// Clean text since the command was written (echo included).
    text: String,
    /// Bytes of `text` already handed to the line sink.
    emitted: usize,
}

/// Timeouts of a session.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NetTimings {
    /// Per-command wait for the prompt.
    pub(crate) command: Duration,
    /// Wait for the first prompt after connecting.
    pub(crate) initial_prompt: Duration,
    /// Wait for the prompt after an interrupt.
    pub(crate) interrupt_grace: Duration,
}

impl NetTimings {
    fn with_command_timeout(command: Duration) -> Self {
        Self {
            command,
            initial_prompt: INITIAL_PROMPT_TIMEOUT,
            interrupt_grace: INTERRUPT_GRACE,
        }
    }
}

/// One live device session.
struct NetSession {
    writer: mpsc::Sender<Vec<u8>>,
    /// Device output; locked only by the running command.
    events: Mutex<mpsc::UnboundedReceiver<NetEvent>>,
    /// Serialises commands. `cancel` never takes it.
    run_lock: Mutex<()>,
    /// Bumped by `cancel`; a running command watches it.
    cancel_tx: watch::Sender<u64>,
    /// `true` while a command is running (so a cancel with nothing running
    /// is a no-op and does not leak into the next command).
    running: AtomicBool,
    /// Set when the link is known to be unusable; the executor reconnects.
    dead: AtomicBool,
    handle: Mutex<Option<Handle<SshHandler>>>,
    shutdown: Arc<AtomicBool>,
    profile: Arc<CompiledProfile>,
    timings: NetTimings,
}

impl NetSession {
    /// Wrap a fresh link: wait for the first prompt, then run the profile's
    /// setup commands.
    async fn start(
        link: NetLink,
        profile: Arc<CompiledProfile>,
        timings: NetTimings,
    ) -> Result<Self> {
        let (cancel_tx, _) = watch::channel(0u64);
        let session = Self {
            writer: link.writer,
            events: Mutex::new(link.events),
            run_lock: Mutex::new(()),
            cancel_tx,
            running: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            handle: Mutex::new(link.handle),
            shutdown: link.shutdown,
            profile,
            timings,
        };
        if let Err(e) = session.sync_initial_prompt().await {
            session.close().await;
            return Err(e);
        }
        let setup = session.profile.setup_commands.clone();
        for command in setup {
            if let Err(e) = session.run(&command, None).await {
                session.close().await;
                return Err(CoreError::Other(format!(
                    "network profile `{}`: setup command `{command}` failed: {e}",
                    session.profile.name
                )));
            }
        }
        Ok(session)
    }

    /// Read the banner until the prompt; nudge with an empty line once if
    /// the device is silent.
    async fn sync_initial_prompt(&self) -> Result<()> {
        let mut events = self.events.lock().await;
        let mut cleaner = Cleaner::default();
        for attempt in 0..2 {
            if attempt == 1 {
                self.write(self.profile.line_ending.as_bytes()).await?;
            }
            let mut collected = Collected {
                text: String::new(),
                emitted: 0,
            };
            let deadline = Instant::now() + self.timings.initial_prompt / 2;
            match self
                .read_until_prompt(&mut events, &mut cleaner, &mut collected, deadline, None, false, &mut |_| {})
                .await
            {
                ReadEnd::Prompt => return Ok(()),
                ReadEnd::Closed => {
                    self.dead.store(true, Ordering::Relaxed);
                    return Err(CoreError::Other(format!(
                        "network device closed the session before showing its prompt (profile `{}`)",
                        self.profile.name
                    )));
                }
                ReadEnd::Timeout | ReadEnd::Cancelled => {}
            }
        }
        Err(CoreError::Other(format!(
            "no device prompt within {}s — does profile `{}` match this device?",
            self.timings.initial_prompt.as_secs(),
            self.profile.name
        )))
    }

    async fn write(&self, bytes: &[u8]) -> Result<()> {
        self.writer
            .send(bytes.to_vec())
            .await
            .map_err(|_| CoreError::Other("network device channel closed".into()))
    }

    /// Read device output into `collected` until the prompt, the deadline,
    /// a closed link or (when `cancel` is given) a cancel request. Pager
    /// prompts are answered on the way (with "quit" once `quitting`). Every
    /// completed output line after the echo is passed to `on_line`.
    #[allow(clippy::too_many_arguments)]
    async fn read_until_prompt(
        &self,
        events: &mut mpsc::UnboundedReceiver<NetEvent>,
        cleaner: &mut Cleaner,
        collected: &mut Collected,
        deadline: Instant,
        mut cancel: Option<&mut watch::Receiver<u64>>,
        quitting: bool,
        on_line: &mut (dyn FnMut(&str) + Send),
    ) -> ReadEnd {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return ReadEnd::Timeout;
            }
            let event = tokio::select! {
                ev = events.recv() => ev,
                _ = tokio::time::sleep(remaining) => return ReadEnd::Timeout,
                changed = async {
                    match cancel.as_mut() {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if changed.is_ok() {
                        return ReadEnd::Cancelled;
                    }
                    // The sender lives as long as the session; a closed
                    // watch only means nobody can cancel any more.
                    cancel = None;
                    continue;
                }
            };
            match event {
                Some(NetEvent::Data(bytes)) => {
                    cleaner.feed(&bytes, &mut collected.text);
                    emit_lines(collected, on_line);
                    let tail = last_line(&collected.text);
                    if self.profile.is_pager(tail) {
                        let cut = collected.text.len() - tail.len();
                        collected.text.truncate(cut);
                        let answer = if quitting {
                            &self.profile.pager_quit
                        } else {
                            &self.profile.pager_continue
                        };
                        if self.write(answer.as_bytes()).await.is_err() {
                            return ReadEnd::Closed;
                        }
                    } else if self.profile.is_prompt(tail) {
                        return ReadEnd::Prompt;
                    }
                }
                Some(NetEvent::Closed) | None => return ReadEnd::Closed,
            }
        }
    }

    /// Run one command line. `on_line` (streaming) receives each output line
    /// as it completes. Returns the whole output with the echo and the final
    /// prompt removed.
    async fn run(
        &self,
        command: &str,
        mut on_line: Option<&mut (dyn FnMut(&str) + Send)>,
    ) -> Result<CommandResult> {
        let _guard = self.run_lock.lock().await;
        let mut events = self.events.lock().await;

        // Stale output (a late line of a previous command) — and a link that
        // died while idle, reported before anything is written, so the
        // executor may safely reconnect and retry.
        while let Ok(event) = events.try_recv() {
            match event {
                NetEvent::Data(bytes) => debug!(len = bytes.len(), "draining stale device output"),
                NetEvent::Closed => {
                    self.dead.store(true, Ordering::Relaxed);
                    return Err(CoreError::ConnectionLost(
                        "network device channel closed".into(),
                    ));
                }
            }
        }
        if self.dead.load(Ordering::Relaxed) {
            return Err(CoreError::ConnectionLost("network device session is closed".into()));
        }

        let mut cancel_rx = self.cancel_tx.subscribe();
        cancel_rx.borrow_and_update();
        self.running.store(true, Ordering::SeqCst);
        let _running = RunningGuard(&self.running);

        let start = Instant::now();
        // Until the prompt is back, a dropped future (the caller gave up on
        // the command) leaves the device mid-command: mark the session dead
        // so the next command reconnects instead of reading this one's tail.
        let mut in_flight = InFlightGuard {
            dead: &self.dead,
            armed: true,
        };
        let line = format!("{command}{}", self.profile.line_ending);
        if self.writer.send(line.into_bytes()).await.is_err() {
            self.dead.store(true, Ordering::Relaxed);
            return Err(CoreError::ConnectionLost("network device channel closed".into()));
        }

        let mut cleaner = Cleaner::default();
        let mut collected = Collected {
            text: String::new(),
            emitted: 0,
        };
        let mut sink = |l: &str| {
            if let Some(f) = on_line.as_mut() {
                f(l);
            }
        };
        let mut echo_filter = EchoFilter::new(command);
        let mut forward = |l: &str| {
            if echo_filter.pass(l) {
                sink(l);
            }
        };
        let deadline = start + self.timings.command;
        let end = self
            .read_until_prompt(
                &mut events,
                &mut cleaner,
                &mut collected,
                deadline,
                Some(&mut cancel_rx),
                false,
                &mut forward,
            )
            .await;

        let interrupted = match end {
            ReadEnd::Prompt => None,
            ReadEnd::Closed => {
                self.dead.store(true, Ordering::Relaxed);
                return Err(CoreError::Other(
                    "network device connection lost while the command was running — its outcome is unknown"
                        .into(),
                ));
            }
            ReadEnd::Timeout => Some(false),
            ReadEnd::Cancelled => Some(true),
        };

        if let Some(by_user) = interrupted {
            // Interrupt, leave any pager, and give the device a moment to
            // come back to its prompt. If it does not, drop the session.
            let came_back = self.write(self.profile.interrupt.as_bytes()).await.is_ok()
                && matches!(
                    self.read_until_prompt(
                        &mut events,
                        &mut cleaner,
                        &mut collected,
                        Instant::now() + self.timings.interrupt_grace,
                        None,
                        true,
                        &mut forward,
                    )
                    .await,
                    ReadEnd::Prompt
                );
            if !came_back {
                drop(events);
                self.close().await;
                return Err(CoreError::Other(if by_user {
                    format!("command interrupted; {SESSION_DROPPED_NOTE}")
                } else {
                    format!(
                        "timeout waiting for the device prompt after {}s; {SESSION_DROPPED_NOTE}",
                        self.timings.command.as_secs()
                    )
                }));
            }
            in_flight.armed = false;
            if !by_user {
                return Err(CoreError::Other(format!(
                    "timeout waiting for the device prompt after {}s; the command was interrupted",
                    self.timings.command.as_secs()
                )));
            }
        }

        in_flight.armed = false;
        let stdout = finish_output(&collected.text, command);
        let stderr = stdout
            .lines()
            .filter(|l| self.profile.is_error(l.trim_start()))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(CommandResult {
            stdout,
            stderr,
            exit_code: None,
            duration: start.elapsed(),
            cwd: None,
        })
    }

    /// Ask the running command to stop. No lock that `run` holds is taken.
    fn cancel(&self) {
        if self.running.load(Ordering::SeqCst) {
            self.cancel_tx.send_modify(|g| *g = g.wrapping_add(1));
        }
    }

    /// Mark the session dead and disconnect.
    async fn close(&self) {
        self.dead.store(true, Ordering::Relaxed);
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.lock().await.take() {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "English").await;
        }
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }
}

/// Marks the session dead if a command's future is dropped before the
/// device prompt came back (see [`NetSession::run`]).
struct InFlightGuard<'a> {
    dead: &'a AtomicBool,
    armed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.dead.store(true, Ordering::Relaxed);
        }
    }
}

/// Clears the `running` flag when a command ends, however it ends.
struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Pass every completed line of `collected` not yet emitted to `on_line`.
fn emit_lines(collected: &mut Collected, on_line: &mut (dyn FnMut(&str) + Send)) {
    while let Some(p) = collected.text[collected.emitted..].find('\n') {
        let end = collected.emitted + p;
        let line = &collected.text[collected.emitted..end];
        on_line(line);
        collected.emitted = end + 1;
    }
}

/// Drops the echoed command line, which the device prints first.
struct EchoFilter {
    command: String,
    first: bool,
}

impl EchoFilter {
    fn new(command: &str) -> Self {
        Self {
            command: command.trim().to_string(),
            first: true,
        }
    }

    /// `false` for the echo line, `true` for real output.
    fn pass(&mut self, line: &str) -> bool {
        if std::mem::take(&mut self.first) {
            return !is_echo(line, &self.command);
        }
        true
    }
}

/// Whether `line` is the device's echo of `command` (possibly after a
/// prompt the device reprinted).
fn is_echo(line: &str, command: &str) -> bool {
    let line = line.trim();
    if command.is_empty() {
        line.is_empty()
    } else {
        line.ends_with(command)
    }
}

/// The final output of a command: echo line and prompt line removed,
/// trailing whitespace trimmed per line, leading and trailing blank lines
/// dropped.
fn finish_output(text: &str, command: &str) -> String {
    // The last line is the prompt (or whatever stopped the read).
    let body = match text.rfind('\n') {
        Some(p) => &text[..p],
        None => "",
    };
    let mut lines: Vec<&str> = body.split('\n').map(str::trim_end).collect();
    if lines.first().is_some_and(|l| is_echo(l, command.trim())) {
        lines.remove(0);
    }
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// PromptExecutor
// ---------------------------------------------------------------------------

/// [`CommandExecutor`](crate::CommandExecutor) for network devices: an SSH
/// shell with a PTY, command boundaries found by the device prompt of a
/// [`PromptProfile`]. See the [module docs](self).
///
/// - `run` / `run_streaming` write one command line and read until the
///   prompt; pager prompts are answered automatically; `exit_code` is
///   always `None`, error lines go to `stderr`.
/// - `cancel` sends the profile's interrupt (Ctrl-C), leaves a pager with
///   `q`, and drops the session if the prompt does not come back in a few
///   seconds; it takes no lock a running command holds.
/// - A timeout interrupts the command the same way and fails it.
/// - A link lost before a command is written is reconnected and the command
///   retried once (when `auto_reconnect` is on); a link lost after that is
///   reported as an unknown outcome and never retried — the next command
///   reconnects.
pub struct PromptExecutor {
    connector: Box<dyn NetConnector>,
    profile: Arc<CompiledProfile>,
    timings: NetTimings,
    auto_reconnect: bool,
    session: StdMutex<Option<Arc<NetSession>>>,
    /// Serialises (re)connects.
    connect_lock: Mutex<()>,
}

impl PromptExecutor {
    /// Connect to `target` over SSH (host key verified as for
    /// [`SshExecutor`](crate::SshExecutor)), open a PTY shell, wait for the
    /// prompt of `profile` and run its setup commands.
    ///
    /// `secrets` supplies the SSH password for `SshAuth::Password` when the
    /// target has none set.
    pub async fn connect(
        target: SshTarget,
        profile: PromptProfile,
        cfg: SshTransportConfig,
        secrets: Arc<dyn SecretProvider>,
    ) -> Result<Self> {
        let command_timeout = cfg.command_timeout;
        let auto_reconnect = cfg.auto_reconnect;
        let connector = SshNetConnector {
            target,
            cfg,
            secrets,
        };
        Self::with_connector(
            Box::new(connector),
            &profile,
            NetTimings::with_command_timeout(command_timeout),
            auto_reconnect,
        )
        .await
    }

    /// Build an executor over any connector and open the first session.
    pub(crate) async fn with_connector(
        connector: Box<dyn NetConnector>,
        profile: &PromptProfile,
        timings: NetTimings,
        auto_reconnect: bool,
    ) -> Result<Self> {
        let exec = Self {
            connector,
            profile: Arc::new(profile.compile()?),
            timings,
            auto_reconnect,
            session: StdMutex::new(None),
            connect_lock: Mutex::new(()),
        };
        exec.ensure_session().await?;
        Ok(exec)
    }

    /// Name of the profile this executor drives.
    pub fn profile_name(&self) -> &str {
        &self.profile.name
    }

    /// Disconnect. The next command reconnects.
    pub async fn close(&self) -> Result<()> {
        let session = self.take_session();
        if let Some(session) = session {
            session.close().await;
        }
        Ok(())
    }

    fn current(&self) -> Option<Arc<NetSession>> {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn take_session(&self) -> Option<Arc<NetSession>> {
        self.session.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// The live session, connecting if there is none or it died.
    async fn ensure_session(&self) -> Result<Arc<NetSession>> {
        if let Some(s) = self.current().filter(|s| !s.is_dead()) {
            return Ok(s);
        }
        let _guard = self.connect_lock.lock().await;
        if let Some(s) = self.current().filter(|s| !s.is_dead()) {
            return Ok(s);
        }
        if let Some(old) = self.take_session() {
            old.close().await;
        }
        let link = self.connector.connect().await?;
        let session = Arc::new(
            NetSession::start(link, self.profile.clone(), self.timings).await?,
        );
        *self.session.lock().unwrap_or_else(|p| p.into_inner()) = Some(session.clone());
        Ok(session)
    }

    /// Run `command` on the live session, reconnecting and retrying once if
    /// the link was found dead before the command was written.
    async fn run_with_retry(&self, command: &str) -> Result<CommandResult> {
        let session = self.ensure_session().await?;
        let first = session.run(command, None).await;
        match first {
            Err(CoreError::ConnectionLost(reason)) if self.auto_reconnect => {
                info!(%reason, profile = %self.profile.name, "network device link lost before dispatch; reconnecting once");
                let session = self.ensure_session().await?;
                session.run(command, None).await
            }
            other => other,
        }
    }
}

#[async_trait::async_trait]
impl crate::CommandExecutor for PromptExecutor {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        self.run_with_retry(command).await
    }

    async fn run_streaming(&self, command: &str) -> Result<mpsc::Receiver<StreamEvent>> {
        let session = self.ensure_session().await?;
        let (tx, rx) = mpsc::channel(64);
        let command = command.to_string();
        tokio::spawn(async move {
            let line_tx = tx.clone();
            let mut on_line = move |l: &str| {
                // A consumer that stops reading must not stall the device
                // read: drop lines it has no room for.
                let _ = line_tx.try_send(StreamEvent::Stdout(format!("{l}\n")));
            };
            match session.run(&command, Some(&mut on_line)).await {
                Ok(result) => {
                    if !result.stderr.is_empty() {
                        let _ = tx.send(StreamEvent::Stderr(format!("{}\n", result.stderr))).await;
                    }
                }
                Err(e) => {
                    let _ = tx.send(StreamEvent::Stderr(format!("{e}\n"))).await;
                }
            }
            let _ = tx.send(StreamEvent::Exit(None)).await;
        });
        Ok(rx)
    }

    async fn cancel(&self) -> Result<()> {
        if let Some(session) = self.current() {
            session.cancel();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandExecutor;
    use std::sync::atomic::AtomicUsize;

    const PROMPT: &str = "R1#";

    /// A scripted device: answers each written line with `respond(line)`.
    /// Returns what to print; `None` closes the link.
    type Responder = Arc<dyn Fn(&str, &DeviceIo) -> DeviceAction + Send + Sync>;

    /// What the device does for one input.
    enum DeviceAction {
        /// Print these chunks (each a separate event).
        Print(Vec<Vec<u8>>),
        /// Print nothing (hang).
        Silent,
        /// Close the link.
        Close,
    }

    /// The test's handle on a device link.
    struct DeviceIo {
        events: mpsc::UnboundedSender<NetEvent>,
    }

    fn print(chunks: &[&str]) -> DeviceAction {
        DeviceAction::Print(chunks.iter().map(|c| c.as_bytes().to_vec()).collect())
    }

    /// Connector that spawns a scripted device per connect.
    struct MockConnector {
        respond: Responder,
        banner: String,
        connects: Arc<AtomicUsize>,
        /// Every input the devices received, in order.
        inputs: Arc<StdMutex<Vec<String>>>,
        /// Event sender of the latest device, for out-of-band events.
        last_io: Arc<StdMutex<Option<mpsc::UnboundedSender<NetEvent>>>>,
    }

    #[async_trait::async_trait]
    impl NetConnector for MockConnector {
        async fn connect(&self) -> Result<NetLink> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            let (writer, mut write_rx) = mpsc::channel::<Vec<u8>>(16);
            let (event_tx, events) = mpsc::unbounded_channel();
            *self.last_io.lock().unwrap() = Some(event_tx.clone());
            let _ = event_tx.send(NetEvent::Data(self.banner.clone().into_bytes()));
            let respond = self.respond.clone();
            let inputs = self.inputs.clone();
            tokio::spawn(async move {
                let io = DeviceIo { events: event_tx };
                while let Some(data) = write_rx.recv().await {
                    let input = String::from_utf8_lossy(&data).into_owned();
                    inputs.lock().unwrap().push(input.clone());
                    match respond(&input, &io) {
                        DeviceAction::Print(chunks) => {
                            for c in chunks {
                                let _ = io.events.send(NetEvent::Data(c));
                            }
                        }
                        DeviceAction::Silent => {}
                        DeviceAction::Close => {
                            let _ = io.events.send(NetEvent::Closed);
                            break;
                        }
                    }
                }
            });
            Ok(NetLink {
                writer,
                events,
                handle: None,
                shutdown: Arc::new(AtomicBool::new(false)),
            })
        }
    }

    struct Harness {
        exec: Arc<PromptExecutor>,
        connects: Arc<AtomicUsize>,
        inputs: Arc<StdMutex<Vec<String>>>,
        last_io: Arc<StdMutex<Option<mpsc::UnboundedSender<NetEvent>>>>,
    }

    async fn harness_with(
        profile: PromptProfile,
        timeout: Duration,
        respond: impl Fn(&str, &DeviceIo) -> DeviceAction + Send + Sync + 'static,
    ) -> Harness {
        let connects = Arc::new(AtomicUsize::new(0));
        let inputs = Arc::new(StdMutex::new(Vec::new()));
        let last_io = Arc::new(StdMutex::new(None));
        let connector = MockConnector {
            respond: Arc::new(respond),
            banner: format!("\r\nWelcome to R1\r\n\r\n{PROMPT}"),
            connects: connects.clone(),
            inputs: inputs.clone(),
            last_io: last_io.clone(),
        };
        let timings = NetTimings {
            command: timeout,
            initial_prompt: Duration::from_millis(400),
            interrupt_grace: Duration::from_millis(300),
        };
        let exec = PromptExecutor::with_connector(Box::new(connector), &profile, timings, true)
            .await
            .expect("connect");
        Harness {
            exec: Arc::new(exec),
            connects,
            inputs,
            last_io,
        }
    }

    async fn harness(
        respond: impl Fn(&str, &DeviceIo) -> DeviceAction + Send + Sync + 'static,
    ) -> Harness {
        harness_with(PromptProfile::generic(), Duration::from_secs(5), respond).await
    }

    /// Echo the command, print `body`, then the prompt.
    fn answer(input: &str, body: &str) -> DeviceAction {
        let cmd = input.trim_end();
        DeviceAction::Print(vec![format!("{cmd}\r\n{body}{PROMPT}").into_bytes()])
    }

    #[tokio::test]
    async fn prompt_is_recognised_and_echo_and_prompt_are_stripped() {
        let h = harness(|input, _| answer(input, "Cisco IOS Software\r\nuptime is 1 day\r\n")).await;
        let r = h.exec.run("show version").await.unwrap();
        assert_eq!(r.stdout, "Cisco IOS Software\nuptime is 1 day");
        assert_eq!(r.stderr, "");
        assert_eq!(r.exit_code, None);
        assert_eq!(r.cwd, None);
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["show version\n"]);
    }

    #[tokio::test]
    async fn prompt_split_across_chunks_is_still_found() {
        let h = harness(|input, _| {
            let cmd = input.trim_end().to_string();
            DeviceAction::Print(vec![
                format!("{cmd}\r\nline one\r\nli").into_bytes(),
                b"ne two\r\nR".to_vec(),
                b"1#".to_vec(),
            ])
        })
        .await;
        let r = h.exec.run("show x").await.unwrap();
        assert_eq!(r.stdout, "line one\nline two");
    }

    #[tokio::test]
    async fn pager_is_answered_and_removed_from_output() {
        let pages = Arc::new(AtomicUsize::new(0));
        let h = harness(move |input, _| match (input, pages.fetch_add(1, Ordering::SeqCst)) {
            ("show run\n", _) => print(&["show run\r\nline 1\r\nline 2\r\n --More-- "]),
            (" ", 1) => print(&["\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}         \u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}line 3\r\n(END)"]),
            // Second page ends with an `(END)` pager; the next space ends it.
            (_, _) => print(&["line 4\r\nR1#"]),
        })
        .await;
        let r = h.exec.run("show run").await.unwrap();
        assert_eq!(r.stdout, "line 1\nline 2\nline 3\nline 4");
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["show run\n", " ", " "]);
    }

    #[tokio::test]
    async fn escape_sequences_and_carriage_returns_are_dropped() {
        let h = harness(|input, _| {
            let cmd = input.trim_end().to_string();
            DeviceAction::Print(vec![
                format!("{cmd}\r\n\u{1b}[1mbold\u{1b}[").into_bytes(),
                b"0m text\r\n\x1b]0;title\x07R1#".to_vec(),
            ])
        })
        .await;
        let r = h.exec.run("show x").await.unwrap();
        assert_eq!(r.stdout, "bold text");
    }

    #[tokio::test]
    async fn error_lines_go_to_stderr_without_an_exit_code() {
        let h = harness(|input, _| {
            answer(input, "        ^\r\n% Invalid input detected at '^' marker.\r\n")
        })
        .await;
        let r = h.exec.run("show bogus").await.unwrap();
        assert_eq!(r.exit_code, None);
        assert_eq!(r.stderr, "% Invalid input detected at '^' marker.");
        assert!(r.stdout.contains("% Invalid input"));
    }

    #[tokio::test]
    async fn setup_commands_run_once_before_the_first_command() {
        let mut profile = PromptProfile::generic();
        profile.setup_commands = vec!["terminal length 0".into()];
        let h = harness_with(profile, Duration::from_secs(5), |input, _| answer(input, "")).await;
        h.exec.run("show clock").await.unwrap();
        assert_eq!(
            h.inputs.lock().unwrap().as_slice(),
            ["terminal length 0\n", "show clock\n"]
        );
    }

    #[tokio::test]
    async fn timeout_interrupts_and_keeps_a_responsive_session() {
        let h = harness_with(PromptProfile::generic(), Duration::from_millis(300), |input, _| {
            match input {
                "ping 10.0.0.1\n" => print(&["ping 10.0.0.1\r\n!!!!"]),
                "\u{3}" => print(&["\r\n^C\r\nR1#"]),
                other => answer(other, "ok\r\n"),
            }
        })
        .await;
        let err = h.exec.run("ping 10.0.0.1").await.unwrap_err();
        assert!(err.to_string().contains("timeout waiting for the device prompt"), "{err}");
        assert!(!err.to_string().contains("session was closed"), "{err}");
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.connects.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn timeout_without_prompt_drops_the_session_and_next_command_reconnects() {
        let h = harness_with(PromptProfile::generic(), Duration::from_millis(200), |input, _| {
            match input {
                "hang\n" | "\u{3}" => DeviceAction::Silent,
                other => answer(other, "ok\r\n"),
            }
        })
        .await;
        let err = h.exec.run("hang").await.unwrap_err();
        assert!(err.to_string().contains("session was closed"), "{err}");
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancel_sends_interrupt_and_returns_partial_output() {
        let h = harness(|input, _| match input {
            "debug all\n" => print(&["debug all\r\nevent 1\r\nevent 2\r\n"]),
            "\u{3}" => print(&["^C\r\nR1#"]),
            other => answer(other, ""),
        })
        .await;
        let exec = h.exec.clone();
        let run = tokio::spawn(async move { exec.run("debug all").await });
        // Wait until the command is on the wire, then cancel.
        while h.inputs.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        h.exec.cancel().await.unwrap();
        let r = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("cancel must not hang")
            .unwrap()
            .unwrap();
        assert!(r.stdout.starts_with("event 1\nevent 2"), "{:?}", r.stdout);
        assert_eq!(r.exit_code, None);
        assert_eq!(h.inputs.lock().unwrap().last().unwrap(), "\u{3}");
    }

    #[tokio::test]
    async fn cancel_in_a_pager_quits_it() {
        let h = harness(|input, _| match input {
            "show log\n" => print(&["show log\r\nentry 1\r\n"]),
            "\u{3}" => print(&["--More--"]),
            "q" => print(&["\r\nR1#"]),
            other => answer(other, ""),
        })
        .await;
        let exec = h.exec.clone();
        let run = tokio::spawn(async move { exec.run("show log").await });
        while h.inputs.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        h.exec.cancel().await.unwrap();
        let r = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r.stdout, "entry 1");
        assert_eq!(
            h.inputs.lock().unwrap().as_slice(),
            ["show log\n", "\u{3}", "q"]
        );
    }

    #[tokio::test]
    async fn dropped_run_forces_a_reconnect() {
        let h = harness(|input, _| match input {
            "show tech\n" => print(&["show tech\r\npart 1\r\n"]),
            other => answer(other, "ok\r\n"),
        })
        .await;
        let dropped = tokio::time::timeout(Duration::from_millis(100), h.exec.run("show tech")).await;
        assert!(dropped.is_err(), "the command must still be running");
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancel_with_nothing_running_is_a_noop_and_does_not_leak() {
        let h = harness(|input, _| answer(input, "ok\r\n")).await;
        h.exec.cancel().await.unwrap();
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["show clock\n"]);
    }

    #[tokio::test]
    async fn link_lost_mid_command_is_an_unknown_outcome_not_retried() {
        let h = harness(|input, _| match input {
            "reload\n" => DeviceAction::Close,
            other => answer(other, "ok\r\n"),
        })
        .await;
        let err = h.exec.run("reload").await.unwrap_err();
        assert!(matches!(err, CoreError::Other(_)), "{err:?}");
        assert!(err.to_string().contains("outcome is unknown"), "{err}");
        // Not retried: the device saw the command once.
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["reload\n"]);
        // The next command reconnects.
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn link_lost_while_idle_reconnects_and_runs_the_command_once() {
        let h = harness(|input, _| answer(input, "ok\r\n")).await;
        let io = h.last_io.lock().unwrap().clone().unwrap();
        io.send(NetEvent::Closed).unwrap();
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["show clock\n"]);
    }

    #[tokio::test]
    async fn streaming_yields_lines_without_echo_and_prompt() {
        let h = harness(|input, _| answer(input, "a\r\nb\r\n% Invalid input\r\n")).await;
        let mut rx = h.exec.run_streaming("show x").await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        let stdout: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Stdout(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(stdout, "a\nb\n% Invalid input\n");
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Stderr(s) if s == "% Invalid input\n")));
        assert!(matches!(events.last(), Some(StreamEvent::Exit(None))));
    }

    #[tokio::test]
    async fn silent_device_fails_connect_with_a_profile_hint() {
        let connector = MockConnector {
            respond: Arc::new(|_, _| DeviceAction::Silent),
            banner: "login ok\r\n".into(),
            connects: Arc::new(AtomicUsize::new(0)),
            inputs: Arc::new(StdMutex::new(Vec::new())),
            last_io: Arc::new(StdMutex::new(None)),
        };
        let timings = NetTimings {
            command: Duration::from_secs(5),
            initial_prompt: Duration::from_millis(200),
            interrupt_grace: Duration::from_millis(100),
        };
        let err = PromptExecutor::with_connector(
            Box::new(connector),
            &PromptProfile::generic(),
            timings,
            true,
        )
        .await
        .err()
        .expect("must fail");
        assert!(err.to_string().contains("profile `generic`"), "{err}");
    }

    #[test]
    fn profile_validation_reports_bad_patterns() {
        let mut p = PromptProfile::generic();
        p.prompt_patterns.clear();
        assert!(p.validate().is_err());
        let mut p = PromptProfile::generic();
        p.pager_patterns.push("(".into());
        let err = p.validate().unwrap_err().to_string();
        assert!(err.contains("pager pattern #3"), "{err}");
        assert!(PromptProfile::generic().validate().is_ok());
    }

    #[test]
    fn generic_prompt_matches_common_prompts_only() {
        let p = PromptProfile::generic().compile().unwrap();
        for ok in ["R1#", "R1>", "user@mx1>", "[admin@MikroTik] >", "sw-01(config)#", "edge01# "] {
            assert!(p.is_prompt(ok), "{ok}");
        }
        for no in ["R1#show version", "uptime is 1 day", "", "  10.0.0.1  >"] {
            assert!(!p.is_prompt(no), "{no}");
        }
        for pager in [" --More-- ", "---(more)---", "---(more 23%)---", "(END)"] {
            assert!(p.is_pager(pager), "{pager}");
        }
    }

    #[test]
    fn cleaner_holds_back_split_utf8_and_escapes() {
        let mut c = Cleaner::default();
        let mut out = String::new();
        let bytes = "привет".as_bytes();
        c.feed(&bytes[..3], &mut out);
        c.feed(b"\x1b", &mut out);
        c.feed(b"[0m", &mut out);
        c.feed(&bytes[3..], &mut out);
        assert_eq!(out, "привет");
        c.feed(b"ab\x08c\r\n\x08x", &mut out);
        assert_eq!(out, "приветac\nx");
    }
}
