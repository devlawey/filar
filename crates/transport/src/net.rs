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

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use regex::Regex;
use russh::client::Handle;
use russh::{ChannelMsg, Disconnect};
use tokio::sync::{mpsc, watch, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use filar_core::{CoreError, Result, SecretProvider, SshTarget};

use crate::ssh::{connect_authenticated, SshHandler, SshTransportConfig};

mod profiles;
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

/// How long a prompt-shaped last line must stay the last thing printed
/// before it ends a command, when it equals the last confirmed prompt.
const PROMPT_SETTLE_KNOWN: Duration = Duration::from_millis(50);

/// The same for a prompt-shaped line unlike the last confirmed prompt (a
/// mode change such as `R1(config)#`, or a fragment of output).
const PROMPT_SETTLE_NEW: Duration = Duration::from_millis(300);

/// Most device output queued while nobody reads it. Past it output is
/// dropped; a command whose output was dropped fails instead of returning
/// it incomplete.
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;

/// Bound on the graceful SSH disconnect when a session closes.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Most data events queued while nobody reads them, however small.
const MAX_QUEUED_EVENTS: usize = 65_536;

/// How long the server gets to answer the PTY and shell requests.
const CHANNEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounds of the drain of stale output before a command: past either the
/// device is printing faster than we can find a boundary.
const STALE_DRAIN_MAX_EVENTS: usize = 4096;
const STALE_DRAIN_MAX_TIME: Duration = Duration::from_millis(200);

/// Appended to an error when the device did not return to its prompt after
/// an interrupt.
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
    /// Output lines dropped from the result (status noise such as Junos
    /// `{master:0}` before a prompt). Empty by default.
    pub strip_patterns: Vec<String>,
    /// Commands that change the device's stored state (`commit`,
    /// `write memory`, `reload`): see [`is_destructive`](Self::is_destructive).
    /// The executor runs them like any other; the confirmation gate above it
    /// uses this to flag them (#714).
    pub destructive_patterns: Vec<String>,
    /// How to reach privileged mode, if the device has one (Cisco
    /// `enable`). `None`: no separate privileged mode.
    pub enable: Option<EnableSpec>,
    /// How configuration changes take effect on this device.
    pub config_model: ConfigModel,
    /// Appended to the SSH user name at login by
    /// [`PromptExecutor::connect`]. RouterOS reads terminal options from it
    /// (`+ct511w4098h`: no colours, no terminal detection, 511×4098, so no
    /// pager) — it has no in-session pager command (#715).
    pub login_suffix: Option<String>,
    /// A read-only command that reveals the device's model and version, for
    /// the status bar ([`PromptExecutor::identify`]).
    pub identify: Option<IdentifySpec>,
}

/// How to learn a device's model and software version with one read-only
/// command (#715). Each pattern is a regular expression whose first capture
/// group is the value; it is matched against the whole output, so use `(?m)`
/// for line anchors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifySpec {
    /// The read-only command (`/system resource print`, `show version`).
    pub command: String,
    /// Captures the model / board name.
    pub model_pattern: String,
    /// Captures the software version.
    pub version_pattern: String,
}

impl IdentifySpec {
    /// Parse the output of [`command`](Self::command): the first non-empty
    /// capture group of each pattern. An invalid pattern yields nothing.
    pub fn parse(&self, output: &str) -> DeviceInfo {
        let capture = |pattern: &str| {
            Regex::new(pattern).ok().and_then(|r| first_capture(&r, output))
        };
        DeviceInfo {
            model: capture(&self.model_pattern),
            version: capture(&self.version_pattern),
        }
    }
}

/// The first non-empty capture group of `r` in `text`, trimmed.
fn first_capture(r: &Regex, text: &str) -> Option<String> {
    let caps = r.captures(text)?;
    caps.iter()
        .skip(1)
        .flatten()
        .map(|m| m.as_str().trim().to_string())
        .find(|v| !v.is_empty())
}

/// A device's model and software version, as far as the identify command
/// revealed them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Model or board name (`CHR`, `RB4011iGS+`).
    pub model: Option<String>,
    /// Software version (`7.12.1 (stable)`).
    pub version: Option<String>,
}

/// How a device enters privileged mode: a command, a password prompt
/// answered with a secret from the `SecretProvider`, and the prompt that
/// proves it worked. Used only by [`PromptExecutor::enable`], an explicit
/// user action — the agent never sends the enable command itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnableSpec {
    /// The command that asks for privileged mode (`enable`).
    pub command: String,
    /// The device's password prompt (regex on the last line, `^Password: ?$`).
    pub password_prompt: String,
    /// A prompt that only privileged mode shows (regex, e.g. `#\s?$`).
    pub privileged_prompt: String,
}

/// How configuration changes take effect on a device (#714).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigModel {
    /// Changes apply to the running configuration as they are typed
    /// (Cisco IOS, IOS-XE, NX-OS); saving them is a separate command.
    Running,
    /// Changes go to a candidate configuration and take effect only on
    /// commit (Juniper Junos). The commit is destructive and always needs
    /// confirmation.
    Candidate {
        /// Enters configuration mode (`configure`).
        enter: String,
        /// Shows the pending candidate diff (`show | compare`).
        compare: String,
        /// Applies the candidate (`commit`).
        commit: String,
        /// Discards the candidate (`rollback 0`).
        discard: String,
        /// Leaves configuration mode (`exit`).
        leave: String,
    },
    /// Changes apply at once (MikroTik RouterOS), but a *safe mode* can be
    /// toggled first: if the session drops while it is on, the changes made
    /// in it are undone — within limits: commands that need a reboot (such
    /// as `reset-configuration`) are not undone, and past 100 changes the
    /// session leaves safe mode and nothing is undone. Worth mentioning
    /// before a risky change.
    SafeMode {
        /// Turns safe mode on and off (Ctrl+X, `\u{18}`).
        toggle: String,
    },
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
            strip_patterns: Vec::new(),
            destructive_patterns: Vec::new(),
            enable: None,
            config_model: ConfigModel::Running,
            login_suffix: None,
            identify: None,
        }
    }

    /// Whether `command` changes the device's stored state according to
    /// this profile's [`destructive_patterns`](Self::destructive_patterns).
    /// An invalid pattern counts as a match (fail closed). The patterns are
    /// compiled on every call: for repeated checks use
    /// [`PromptExecutor::is_destructive`], which uses the compiled profile.
    pub fn is_destructive(&self, command: &str) -> bool {
        let command = command.trim();
        self.destructive_patterns
            .iter()
            .any(|p| Regex::new(p).map_or(true, |r| r.is_match(command)))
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
        let enable = match &self.enable {
            None => None,
            Some(spec) => {
                if spec.command.trim().is_empty() {
                    return Err(CoreError::Config(format!(
                        "network profile `{}` has an empty enable command",
                        self.name
                    )));
                }
                let one = |kind: &str, p: &String| compile(kind, std::slice::from_ref(p)).map(|mut v| v.remove(0));
                Some(CompiledEnable {
                    command: spec.command.clone(),
                    password_prompt: one("enable password prompt", &spec.password_prompt)?,
                    privileged_prompt: one("privileged prompt", &spec.privileged_prompt)?,
                })
            }
        };
        let identify = match &self.identify {
            None => None,
            Some(spec) => {
                if spec.command.trim().is_empty() {
                    return Err(CoreError::Config(format!(
                        "network profile `{}` has an empty identify command",
                        self.name
                    )));
                }
                let one = |kind: &str, p: &String| compile(kind, std::slice::from_ref(p)).map(|mut v| v.remove(0));
                Some(CompiledIdentify {
                    command: spec.command.clone(),
                    model: one("identify model", &spec.model_pattern)?,
                    version: one("identify version", &spec.version_pattern)?,
                })
            }
        };
        if self.login_suffix.as_deref().is_some_and(|s| s.chars().any(char::is_whitespace)) {
            return Err(CoreError::Config(format!(
                "network profile `{}` has whitespace in its login suffix",
                self.name
            )));
        }
        Ok(CompiledProfile {
            identify,
            name: self.name.clone(),
            prompts: compile("prompt", &self.prompt_patterns)?,
            pagers: compile("pager", &self.pager_patterns)?,
            errors: compile("error", &self.error_patterns)?,
            strips: compile("strip", &self.strip_patterns)?,
            destructive: compile("destructive", &self.destructive_patterns)?,
            config_model: self.config_model.clone(),
            enable,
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
    strips: Vec<Regex>,
    identify: Option<CompiledIdentify>,
    destructive: Vec<Regex>,
    config_model: ConfigModel,
    enable: Option<CompiledEnable>,
    pager_continue: String,
    pager_quit: String,
    setup_commands: Vec<String>,
    interrupt: String,
    line_ending: String,
}

/// An [`IdentifySpec`] with its patterns compiled.
#[derive(Debug)]
struct CompiledIdentify {
    command: String,
    model: Regex,
    version: Regex,
}

impl CompiledIdentify {
    fn parse(&self, output: &str) -> DeviceInfo {
        DeviceInfo {
            model: first_capture(&self.model, output),
            version: first_capture(&self.version, output),
        }
    }
}

/// An [`EnableSpec`] with its patterns compiled.
#[derive(Debug)]
struct CompiledEnable {
    command: String,
    password_prompt: Regex,
    privileged_prompt: Regex,
}

impl CompiledProfile {
    fn is_strip(&self, line: &str) -> bool {
        self.strips.iter().any(|r| r.is_match(line))
    }

    fn is_prompt(&self, line: &str) -> bool {
        self.prompts.iter().any(|r| r.is_match(line))
    }

    /// Where a pager marker starts in `line`, if `line` ends in one.
    fn pager_start(&self, line: &str) -> Option<usize> {
        let end = line.trim_end().len();
        self.pagers
            .iter()
            .flat_map(|r| r.find_iter(line))
            .filter(|m| m.end() >= end)
            .map(|m| m.start())
            .min()
    }

    fn is_error(&self, line: &str) -> bool {
        self.errors.iter().any(|r| r.is_match(line))
    }
}

// ---------------------------------------------------------------------------
// Terminal output cleaning
// ---------------------------------------------------------------------------

/// Turns raw PTY bytes into plain text: escape sequences dropped, a bare
/// `\r` returning to the start of the line (`\r\n` is a line ending), backspace erasing the previous character of the current line,
/// other control characters dropped. A sequence or UTF-8 character split
/// across chunks is held back until the rest arrives.
#[derive(Debug, Default)]
struct Cleaner {
    /// Bytes held back from the previous chunk (an unfinished escape
    /// sequence or UTF-8 character).
    pending: Vec<u8>,
    /// Backspaces still owed to a pager marker that was cut from the
    /// output: the device erases the marker with them, and they must not
    /// eat the output that preceded it on the line.
    absorb_backspaces: usize,
    /// A bare `\r` was seen: unless `\n` follows (a line ending), the
    /// next character starts the line over (Junos erases its pager marker
    /// with `\r`, spaces, `\r`).
    carriage_return: bool,
    /// Length of the output that a pager erasure must not touch: the text
    /// before a pager marker cut from the middle of a line.
    protected_len: usize,
}

impl Cleaner {
    /// Feed `chunk` and append the resulting text to `out`.
    fn feed(&mut self, chunk: &[u8], out: &mut String) {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);

        // Pass 1: drop escape sequences; hold back an unfinished one.
        let mut plain = Vec::with_capacity(bytes.len());
        let mut held_escape = Vec::new();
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
                    held_escape = bytes[i..].to_vec();
                    break;
                }
            }
        }

        // Pass 2: decode UTF-8. Invalid bytes become U+FFFD one by one; an
        // unfinished character at the very end is held back (in front of
        // any held-back escape), even after an invalid byte earlier on.
        let mut text = String::with_capacity(plain.len());
        let mut rest = &plain[..];
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    text.push_str(s);
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    // `valid` bytes are UTF-8 by the error's own contract.
                    text.push_str(&String::from_utf8_lossy(&rest[..valid]));
                    match e.error_len() {
                        Some(n) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &rest[valid + n..];
                        }
                        None => {
                            self.pending = rest[valid..].to_vec();
                            break;
                        }
                    }
                }
            }
        }
        self.pending.extend_from_slice(&held_escape);

        // Pass 3: line discipline.
        for c in text.chars() {
            if c == '\r' {
                self.carriage_return = true;
                continue;
            }
            if std::mem::take(&mut self.carriage_return) && c != '\n' {
                let line_start = out.rfind('\n').map_or(0, |p| p + 1);
                out.truncate(line_start.max(self.protected_len.min(out.len())));
            }
            match c {
                '\n' | '\t' => out.push(c),
                '\u{8}' => {
                    if self.absorb_backspaces > 0 {
                        self.absorb_backspaces -= 1;
                    } else if out.len() > self.protected_len
                        && out.chars().next_back().is_some_and(|last| last != '\n')
                    {
                        out.pop();
                    }
                }
                c if c.is_control() => {}
                c => {
                    // Any other character means the erasure (if any) is
                    // over; the usual "spaces, then backspaces" overwrite
                    // that follows works on the spaces themselves.
                    self.absorb_backspaces = 0;
                    out.push(c);
                }
            }
        }
    }
}

/// Length of the escape sequence at the start of `bytes` (which starts with
/// ESC), or `None` when it is not finished yet.
fn escape_len(bytes: &[u8]) -> Option<usize> {
    let next = *bytes.get(1)?;
    match next {
        // CSI: parameter and intermediate bytes (0x20..=0x3f), then a final
        // byte in 0x40..=0x7e. Anything else means a malformed sequence:
        // drop only `ESC [` and keep the rest as text.
        b'[' => {
            for (p, &b) in bytes[2..].iter().enumerate() {
                if (0x40..=0x7e).contains(&b) {
                    return Some(p + 3);
                }
                if !(0x20..=0x3f).contains(&b) {
                    return Some(2);
                }
            }
            None
        }
        // DCS, SOS, PM, APC: a string that ends only at ST (ESC \).
        b'P' | b'X' | b'^' | b'_' => {
            let body = &bytes[2..];
            body.windows(2)
                .position(|w| w == b"\x1b\\")
                .map(|p| p + 4)
        }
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

/// Byte accounting shared by both ends of a link's event queue: the device
/// side refuses to queue more than [`MAX_QUEUED_BYTES`], so a chatty device
/// cannot grow memory while no command reads (#712 review).
#[derive(Debug, Default)]
pub(crate) struct QueueStats {
    /// Bytes queued and not yet read.
    queued: AtomicUsize,
    /// Events queued and not yet read (small chunks cost memory too).
    events: AtomicUsize,
    /// Set when output was dropped because the queue was full.
    overflowed: AtomicBool,
}

impl QueueStats {
    /// Account for one data event taken by the reader.
    fn took(&self, len: usize) {
        self.queued.fetch_sub(len, Ordering::SeqCst);
        self.events.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Device side of a link's event queue.
#[derive(Clone)]
pub(crate) struct EventQueue {
    tx: mpsc::UnboundedSender<NetEvent>,
    stats: Arc<QueueStats>,
}

impl EventQueue {
    /// A new queue and its reading end.
    pub(crate) fn new() -> (Self, mpsc::UnboundedReceiver<NetEvent>, Arc<QueueStats>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let stats = Arc::new(QueueStats::default());
        (
            Self {
                tx,
                stats: stats.clone(),
            },
            rx,
            stats,
        )
    }

    /// Queue device output, or drop it (and flag the overflow) when the
    /// queue is full. `false` when nobody reads any more.
    pub(crate) fn push_data(&self, data: Vec<u8>) -> bool {
        let len = data.len();
        // Empty data carries nothing and would only grow the queue.
        if len == 0 {
            return !self.tx.is_closed();
        }
        if self.stats.queued.load(Ordering::SeqCst) + len > MAX_QUEUED_BYTES
            || self.stats.events.load(Ordering::SeqCst) >= MAX_QUEUED_EVENTS
        {
            self.stats.overflowed.store(true, Ordering::SeqCst);
            return !self.tx.is_closed();
        }
        self.stats.queued.fetch_add(len, Ordering::SeqCst);
        self.stats.events.fetch_add(1, Ordering::SeqCst);
        if self.tx.send(NetEvent::Data(data)).is_err() {
            self.stats.queued.fetch_sub(len, Ordering::SeqCst);
            self.stats.events.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Report the closure. Never dropped for lack of room.
    pub(crate) fn push_closed(&self) {
        let _ = self.tx.send(NetEvent::Closed);
    }
}

/// One live connection to a device: bytes go out through `writer`, events
/// come in through `events`. For SSH, a task bridging the russh channel sits
/// behind these; tests put a scripted device there.
pub(crate) struct NetLink {
    pub(crate) writer: mpsc::Sender<Vec<u8>>,
    pub(crate) events: mpsc::UnboundedReceiver<NetEvent>,
    pub(crate) stats: Arc<QueueStats>,
    /// The SSH connection, to disconnect on close. `None` for test links.
    pub(crate) handle: Option<Handle<SshHandler>>,
    /// Cancelled when the session closes: the bridge task stops at once,
    /// even in the middle of a write that waits for the server's window.
    pub(crate) shutdown: CancellationToken,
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

/// Wait for the server's answer to a channel request sent with
/// `want_reply`. Output that arrives meanwhile is kept and returned, so a
/// banner printed before the answer is not lost.
async fn wait_channel_reply(
    channel: &mut russh::Channel<russh::client::Msg>,
    what: &str,
    early: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let early_bytes = |e: &Vec<Vec<u8>>| e.iter().map(Vec::len).sum::<usize>();
    let answer = tokio::time::timeout(CHANNEL_REQUEST_TIMEOUT, async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure) => {
                    return Err(CoreError::Other(format!("the server refused the {what} request")))
                }
                Some(ChannelMsg::Data { ref data }) | Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                    if data.is_empty() {
                        continue;
                    }
                    // The same limits as the event queue apply before the
                    // session exists.
                    if early_bytes(early) + data.len() > MAX_QUEUED_BYTES || early.len() >= MAX_QUEUED_EVENTS {
                        return Err(CoreError::Other(format!(
                            "the server printed more than the output limit ({}) while setting up {what}",
                            queue_limits()
                        )));
                    }
                    early.push(data.to_vec())
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                    return Err(CoreError::Other(format!(
                        "channel closed while requesting {what}"
                    )))
                }
                Some(_) => {}
            }
        }
    })
    .await
    .map_err(|_| CoreError::Other(format!("no answer to the {what} request")))?;
    answer
}

/// The output limits, for messages.
fn queue_limits() -> String {
    format!(
        "{} MiB or {} chunks",
        MAX_QUEUED_BYTES / (1024 * 1024),
        MAX_QUEUED_EVENTS
    )
}

#[async_trait::async_trait]
impl NetConnector for SshNetConnector {
    async fn connect(&self) -> Result<NetLink> {
        let handle = connect_authenticated(&self.target, &self.cfg, self.secrets.as_ref()).await?;
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| CoreError::Other(format!("failed to open channel: {e}")))?;
        channel
            .request_pty(true, PTY_TERM, PTY_COLUMNS, PTY_ROWS, 0, 0, &[])
            .await
            .map_err(|e| CoreError::Other(format!("failed to request a PTY: {e}")))?;
        let mut early = Vec::new();
        wait_channel_reply(&mut channel, "PTY", &mut early).await?;
        channel
            .request_shell(true)
            .await
            .map_err(|e| CoreError::Other(format!("failed to request shell: {e}")))?;
        wait_channel_reply(&mut channel, "shell", &mut early).await?;

        let (writer, write_rx) = mpsc::channel::<Vec<u8>>(16);
        let (queue, events, stats) = EventQueue::new();
        for data in early {
            queue.push_data(data);
        }
        let shutdown = CancellationToken::new();
        tokio::spawn(bridge_task(channel, write_rx, queue, shutdown.clone()));
        info!(host = %self.target.host, port = self.target.port, "network device shell opened (PTY)");
        Ok(NetLink {
            writer,
            events,
            stats,
            handle: Some(handle),
            shutdown,
        })
    }
}

/// Sole owner of the russh channel: writes what comes from `write_rx`,
/// forwards what the device prints to `queue`. Every wait — including a
/// write blocked on the server's window, which a disconnect alone does not
/// release in russh — gives way to `shutdown`, so a closed session leaves
/// no task behind.
async fn bridge_task(
    mut channel: russh::Channel<russh::client::Msg>,
    mut write_rx: mpsc::Receiver<Vec<u8>>,
    queue: EventQueue,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                info!("network device: bridge stopped (shutdown)");
                break;
            }
            data = write_rx.recv() => match data {
                Some(data) => {
                    let written = tokio::select! {
                        r = channel.data(&data[..]) => r,
                        _ = shutdown.cancelled() => {
                            info!("network device: pending write abandoned (shutdown)");
                            break;
                        }
                    };
                    if let Err(e) = written {
                        warn!(error = %e, "network device: failed to write to channel");
                        queue.push_closed();
                        break;
                    }
                }
                None => break,
            },
            msg = channel.wait() => match msg {
                // With a PTY the server merges stderr into the data stream;
                // extended data, if any, is output all the same.
                Some(ChannelMsg::Data { ref data }) | Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                    if !queue.push_data(data.to_vec()) {
                        break;
                    }
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                    if shutdown.is_cancelled() {
                        info!("network device: channel closed (shutdown)");
                    } else {
                        warn!("network device: channel closed unexpectedly");
                    }
                    queue.push_closed();
                    break;
                }
                _ => {}
            },
        }
    }
    debug!("network device bridge task exited");
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

/// Cancellation shared by an executor and its sessions. Every command gets
/// an id when it is *requested* (before `run_streaming` returns), and
/// `cancel()` raises a watermark to the newest id handed out so far: every
/// command with an id at or below it is cancelled — running, queued or not
/// yet dispatched — and commands requested later are not. So a delayed
/// cancel never hits a newer command, and a cancel with nothing running
/// does not leak into the next one. No lock is involved (#712 review).
struct CancelState {
    next_id: AtomicU64,
    watermark: watch::Sender<u64>,
}

impl CancelState {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            watermark: watch::channel(0).0,
        }
    }

    /// Register a new command.
    fn register(&self) -> CommandTicket {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        CommandTicket {
            id,
            rx: self.watermark.subscribe(),
        }
    }

    /// Cancel every command registered so far.
    fn cancel_all_registered(&self) {
        let newest = self.next_id.load(Ordering::SeqCst).saturating_sub(1);
        self.watermark.send_modify(|w| *w = (*w).max(newest));
    }
}

/// A registered command's view of cancellation.
struct CommandTicket {
    id: u64,
    rx: watch::Receiver<u64>,
}

impl CommandTicket {
    fn is_cancelled(&self) -> bool {
        *self.rx.borrow() >= self.id
    }

    /// Resolves once this command is cancelled.
    async fn cancelled(&mut self) {
        loop {
            if *self.rx.borrow_and_update() >= self.id {
                return;
            }
            if self.rx.changed().await.is_err() {
                // The sender lives as long as the executor; without it
                // nobody can cancel any more.
                std::future::pending::<()>().await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Session: one link plus the prompt protocol
// ---------------------------------------------------------------------------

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

/// How a read until the prompt ended.
enum ReadEnd {
    /// The prompt came back (and stayed: nothing followed it).
    Prompt,
    /// The deadline passed.
    Timeout,
    /// The link closed.
    Closed,
    /// A cancel was requested (only reported when the caller watches for
    /// it).
    Cancelled,
    /// Output was dropped because the queue was full.
    Overflow,
}

/// How a bounded write to the device ended.
enum WriteOutcome {
    Written,
    Closed,
    TimedOut,
    /// The command was cancelled before the bytes could be queued.
    Cancelled,
}

/// The stable part of a prompt — the host name, without a leading `[` and
/// without the mode suffix and prompt character (`R1` for `R1(config)#`,
/// `admin@MikroTik` for `[admin@MikroTik] >`). Used to tell a mode change
/// from an output line that merely looks like a prompt (`50%`).
fn prompt_base(prompt: &str) -> &str {
    let s = prompt.trim_start().trim_start_matches('[');
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || "_.@:/~-".contains(c)))
        .unwrap_or(s.len());
    &s[..end]
}

/// The prompt character: the last non-blank character (`#`, `>`, `$`, `%`).
fn prompt_char(prompt: &str) -> Option<char> {
    prompt.trim_end().chars().next_back()
}

/// Whether a prompt may change from `from` to `to` within a command:
/// unchanged, or between user and privileged mode (`>` or `$` ↔ `#`).
/// Anything else (`50#` → `50%`) is taken for output, not a prompt.
fn prompt_char_compatible(from: Option<char>, to: Option<char>) -> bool {
    from == to
        || matches!(
            (from, to),
            (Some('>' | '$'), Some('#')) | (Some('#'), Some('>' | '$'))
        )
}

/// Collected text of one read and where its lines stand.
#[derive(Default)]
struct Collected {
    /// Clean text since the command was written (echo included).
    text: String,
    /// Bytes of `text` already handed to the line sink.
    emitted: usize,
    /// A pager prompt was answered and the device has printed nothing
    /// since: an interrupt now should leave the pager (`pager_quit`).
    at_pager: bool,
}

/// One live device session.
struct NetSession {
    writer: mpsc::Sender<Vec<u8>>,
    /// Device output; locked only by the running command.
    events: Mutex<mpsc::UnboundedReceiver<NetEvent>>,
    stats: Arc<QueueStats>,
    /// Serialises commands. `cancel` never takes it.
    run_lock: Mutex<()>,
    /// Set when the link is known to be unusable; the executor reconnects.
    dead: AtomicBool,
    /// The last confirmed prompt line: a candidate equal to it is confirmed
    /// faster than a new one.
    last_prompt: StdMutex<Option<String>>,
    handle: Mutex<Option<Handle<SshHandler>>>,
    shutdown: CancellationToken,
    profile: Arc<CompiledProfile>,
    timings: NetTimings,
}

/// The line sink of a streaming run.
type LineSink<'a> = &'a mut (dyn FnMut(&str) + Send);

impl NetSession {
    /// Wrap a fresh link: wait for the first prompt, then run the profile's
    /// setup commands. A setup command that prints a device error fails the
    /// session.
    async fn start(
        link: NetLink,
        profile: Arc<CompiledProfile>,
        timings: NetTimings,
        cancel: &CancelState,
    ) -> Result<Self> {
        let session = Self {
            writer: link.writer,
            events: Mutex::new(link.events),
            stats: link.stats,
            run_lock: Mutex::new(()),
            dead: AtomicBool::new(false),
            last_prompt: StdMutex::new(None),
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
            let failure = match session.run(&command, cancel.register(), None).await {
                Ok(_) if session.is_dead() => Some("the session closed while it ran".into()),
                Ok(r) if r.stderr.is_empty() => None,
                Ok(r) => Some(r.stderr),
                Err(e) => Some(e.to_string()),
            };
            if let Some(why) = failure {
                session.close().await;
                return Err(CoreError::Other(format!(
                    "network profile `{}`: setup command `{command}` failed: {why}",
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
            let deadline = Instant::now() + self.timings.initial_prompt / 2;
            if attempt == 1 && self.write_by(self.profile.line_ending.as_bytes(), deadline).await.is_err() {
                break;
            }
            let mut collected = Collected::default();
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
                ReadEnd::Timeout | ReadEnd::Cancelled | ReadEnd::Overflow => {}
            }
        }
        Err(CoreError::Other(format!(
            "no device prompt within {:.1}s — does profile `{}` match this device?",
            self.timings.initial_prompt.as_secs_f64(),
            self.profile.name
        )))
    }

    /// Queue `bytes` for the device, waiting for room no later than
    /// `deadline`. `Err(true)` when the link is gone, `Err(false)` on
    /// timeout.
    async fn write_by(&self, bytes: &[u8], deadline: Instant) -> std::result::Result<(), bool> {
        match tokio::time::timeout_at(deadline.into(), self.writer.send(bytes.to_vec())).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(true),
            Err(_) => Err(false),
        }
    }

    /// [`write_by`](Self::write_by) that also gives way to a cancel of
    /// `ticket` while it waits for room: the bytes are then not queued.
    async fn write_or_cancel(
        &self,
        bytes: &[u8],
        deadline: Instant,
        ticket: Option<&mut CommandTicket>,
    ) -> WriteOutcome {
        let write = self.write_by(bytes, deadline);
        let outcome = match ticket {
            Some(t) => tokio::select! {
                biased;
                _ = t.cancelled() => return WriteOutcome::Cancelled,
                r = write => r,
            },
            None => write.await,
        };
        match outcome {
            Ok(()) => WriteOutcome::Written,
            Err(true) => WriteOutcome::Closed,
            Err(false) => WriteOutcome::TimedOut,
        }
    }

    /// Read device output into `collected` until the prompt, the deadline,
    /// a closed link, an overflow or (when `ticket` is given) a cancel.
    /// Pager prompts are answered on the way (with "quit" once `quitting`).
    /// Every completed output line is passed to `on_line`.
    ///
    /// A prompt-shaped last line ends the read only once nothing follows it
    /// for a short settle time — longer for a line unlike the last
    /// confirmed prompt — so a fragment of output that happens to look
    /// like a prompt (`50%`, `R1#` at the end of one SSH packet) does not
    /// end the command early (#712 review).
    #[allow(clippy::too_many_arguments)]
    async fn read_until_prompt(
        &self,
        events: &mut mpsc::UnboundedReceiver<NetEvent>,
        cleaner: &mut Cleaner,
        collected: &mut Collected,
        deadline: Instant,
        mut ticket: Option<&mut CommandTicket>,
        quitting: bool,
        on_line: LineSink<'_>,
    ) -> ReadEnd {
        // A command's own read (it has a ticket) is strict: a prompt
        // candidate must share the host name of the last confirmed prompt,
        // and the deadline is a timeout. Connect and recovery reads accept
        // any prompt-shaped line and confirm a pending one at the deadline.
        let strict = ticket.is_some();
        // Text already collected may end in a prompt (it arrived before this
        // read started): that is a candidate too.
        let mut prompt_until: Option<Instant> = if collected.text.is_empty() {
            None
        } else {
            self.prompt_settle(last_line(&collected.text), strict)
                .map(|settle| Instant::now() + settle)
        };
        loop {
            let settled = prompt_until.is_some_and(|p| {
                let now = Instant::now();
                now >= p || (!strict && now >= deadline)
            });
            if settled {
                // Output that arrived (or was dropped) during the settle
                // time comes first: the candidate was not the end.
                if self.stats.overflowed.load(Ordering::SeqCst) {
                    return ReadEnd::Overflow;
                }
                if events.is_empty() {
                    let line = last_line(&collected.text).to_string();
                    *self.last_prompt.lock().unwrap_or_else(|p| p.into_inner()) = Some(line);
                    return ReadEnd::Prompt;
                }
                prompt_until = None;
            }
            if Instant::now() >= deadline {
                return ReadEnd::Timeout;
            }
            let wake = prompt_until.map_or(deadline, |p| p.min(deadline));
            let event = tokio::select! {
                ev = events.recv() => ev,
                _ = tokio::time::sleep_until(wake.into()) => continue,
                _ = async {
                    match ticket.as_mut() {
                        Some(t) => t.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => return ReadEnd::Cancelled,
            };
            match event {
                Some(NetEvent::Data(bytes)) => {
                    self.stats.took(bytes.len());
                    if self.stats.overflowed.load(Ordering::SeqCst) {
                        return ReadEnd::Overflow;
                    }
                    collected.at_pager = false;
                    prompt_until = None;
                    cleaner.feed(&bytes, &mut collected.text);
                    emit_lines(collected, on_line);
                    let tail = last_line(&collected.text);
                    if let Some(start) = self.profile.pager_start(tail) {
                        // Cut only the pager marker: text before it on the
                        // same line is output.
                        // Blank text before the marker belongs to it.
                        let start = if tail[..start].trim().is_empty() { 0 } else { start };
                        let cut = collected.text.len() - tail.len() + start;
                        cleaner.absorb_backspaces = collected.text[cut..].chars().count();
                        collected.text.truncate(cut);
                        cleaner.protected_len = cut;
                        // At the pager from now on, whether or not the
                        // reply below gets queued.
                        collected.at_pager = true;
                        let answer = if quitting {
                            &self.profile.pager_quit
                        } else {
                            &self.profile.pager_continue
                        };
                        match self.write_or_cancel(answer.as_bytes(), deadline, ticket.as_deref_mut()).await {
                            WriteOutcome::Written => {}
                            WriteOutcome::Closed => return ReadEnd::Closed,
                            WriteOutcome::TimedOut => return ReadEnd::Timeout,
                            WriteOutcome::Cancelled => return ReadEnd::Cancelled,
                        }
                    } else if let Some(settle) = self.prompt_settle(tail, strict) {
                        prompt_until = Some(Instant::now() + settle);
                    }
                }
                Some(NetEvent::Closed) | None => return ReadEnd::Closed,
            }
        }
    }

    /// How long a prompt-shaped `tail` must stay the last thing printed to
    /// be confirmed, or `None` when it is no prompt candidate. In a strict
    /// read a new prompt must keep the host name and prompt character of
    /// the last confirmed one (see [`read_until_prompt`](Self::read_until_prompt)).
    fn prompt_settle(&self, tail: &str, strict: bool) -> Option<Duration> {
        if !self.profile.is_prompt(tail) {
            return None;
        }
        let last = self
            .last_prompt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let known = last.as_deref() == Some(tail);
        let same_host = match last.as_deref() {
            Some(last) if !prompt_base(last).is_empty() => {
                prompt_base(tail) == prompt_base(last)
                    && prompt_char_compatible(prompt_char(last), prompt_char(tail))
            }
            _ => true,
        };
        if known || same_host || !strict {
            Some(if known { PROMPT_SETTLE_KNOWN } else { PROMPT_SETTLE_NEW })
        } else {
            None
        }
    }

    /// Drain output left over from earlier (late lines, console messages)
    /// before a command, bounded in time and amount. A closure found here is
    /// reported as [`CoreError::ConnectionLost`]: nothing was written yet,
    /// so the executor may reconnect and retry.
    fn drain_stale(&self, events: &mut mpsc::UnboundedReceiver<NetEvent>) -> Result<()> {
        let started = Instant::now();
        let mut drained = 0usize;
        loop {
            match events.try_recv() {
                Ok(NetEvent::Data(bytes)) => {
                    self.stats.took(bytes.len());
                    drained += 1;
                    if drained >= STALE_DRAIN_MAX_EVENTS || started.elapsed() >= STALE_DRAIN_MAX_TIME {
                        self.dead.store(true, Ordering::Relaxed);
                        return Err(CoreError::Other(
                            "the network device keeps printing between commands; no command boundary \
                             could be found, so nothing was sent and the session was closed"
                                .into(),
                        ));
                    }
                }
                Ok(NetEvent::Closed) => {
                    self.dead.store(true, Ordering::Relaxed);
                    return Err(CoreError::ConnectionLost("network device channel closed".into()));
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.dead.store(true, Ordering::Relaxed);
                    return Err(CoreError::ConnectionLost("network device channel closed".into()));
                }
            }
        }
        if drained > 0 {
            debug!(events = drained, "drained stale device output");
        }
        // Whatever overflowed while idle was stale output; start clean.
        self.stats.overflowed.store(false, Ordering::SeqCst);
        if self.dead.load(Ordering::Relaxed) {
            return Err(CoreError::ConnectionLost("network device session is closed".into()));
        }
        Ok(())
    }

    /// Run one command line. `on_line` (streaming) receives each output line
    /// as it completes. Returns the whole output with the echo and the final
    /// prompt removed.
    async fn run(
        &self,
        command: &str,
        mut ticket: CommandTicket,
        on_line: Option<LineSink<'_>>,
    ) -> Result<CommandResult> {
        let _guard = self.run_lock.lock().await;
        let mut events = self.events.lock().await;
        if let Err(e) = self.drain_stale(&mut events) {
            if !matches!(e, CoreError::ConnectionLost(_)) {
                drop(events);
                self.close().await;
            }
            return Err(e);
        }
        if ticket.is_cancelled() {
            return Err(CoreError::Other(
                "command cancelled before it was sent to the device".into(),
            ));
        }

        let start = Instant::now();
        let deadline = start.checked_add(self.timings.command).ok_or_else(|| {
            CoreError::Config("command_timeout is too large to be represented".into())
        })?;
        // Until the prompt is back, a dropped future (the caller gave up on
        // the command) leaves the device mid-command: mark the session dead
        // so the next command reconnects instead of reading this one's tail.
        let mut in_flight = InFlightGuard {
            dead: &self.dead,
            armed: true,
        };
        let line = format!("{command}{}", self.profile.line_ending);
        match self.write_or_cancel(line.as_bytes(), deadline, Some(&mut ticket)).await {
            WriteOutcome::Written => {}
            WriteOutcome::Cancelled => {
                // The send was abandoned before it queued anything.
                in_flight.armed = false;
                return Err(CoreError::Other(
                    "command cancelled before it was sent to the device".into(),
                ));
            }
            WriteOutcome::Closed => {
                self.dead.store(true, Ordering::Relaxed);
                return Err(CoreError::ConnectionLost("network device channel closed".into()));
            }
            WriteOutcome::TimedOut => {
                // Not written: the command never reached the device.
                in_flight.armed = false;
                self.dead.store(true, Ordering::Relaxed);
                return Err(CoreError::Other(
                    "the network device did not accept input in time; nothing was sent and the \
                     session was closed"
                        .into(),
                ));
            }
        }

        let mut cleaner = Cleaner::default();
        let mut collected = Collected::default();
        let mut sink = on_line;
        let mut echo_filter = EchoFilter::new(command, self.profile.clone());
        let strip_profile = self.profile.clone();
        let mut forward = |l: &str| {
            if echo_filter.pass(l) && !strip_profile.is_strip(l.trim()) {
                if let Some(f) = sink.as_mut() {
                    f(l);
                }
            }
        };
        let end = self
            .read_until_prompt(
                &mut events,
                &mut cleaner,
                &mut collected,
                deadline,
                Some(&mut ticket),
                false,
                &mut forward,
            )
            .await;

        let by_user = match end {
            ReadEnd::Prompt => None,
            ReadEnd::Closed => {
                self.dead.store(true, Ordering::Relaxed);
                return Err(CoreError::Other(
                    "network device connection lost while the command was running — its outcome is unknown"
                        .into(),
                ));
            }
            ReadEnd::Overflow => {
                drop(events);
                self.close().await;
                return Err(CoreError::Other(format!(
                    "the command printed more than the output limit ({}) faster than it could be read; \
                     its output is incomplete and the session was closed",
                    queue_limits()
                )));
            }
            ReadEnd::Timeout => Some(false),
            ReadEnd::Cancelled => Some(true),
        };

        if let Some(by_user) = by_user {
            // After an interrupt the session is never reused: a prompt that
            // predates the interrupt cannot be told from the one it
            // causes, and a late one would end the next command early.
            // The prompt is still awaited briefly to collect the output.
            let came_back = self
                .interrupt(&mut events, &mut cleaner, &mut collected, &mut forward)
                .await;
            drop(events);
            self.close().await;
            if !by_user {
                return Err(CoreError::Other(format!(
                    "timeout waiting for the device prompt after {:.1}s; the command was interrupted and \
                     the session was closed (the next command reconnects)",
                    self.timings.command.as_secs_f64()
                )));
            }
            if !came_back {
                return Err(CoreError::Other(format!("command interrupted; {SESSION_DROPPED_NOTE}")));
            }
        }

        in_flight.armed = false;
        let stdout = finish_output(&collected.text, command, &self.profile);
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

    /// Stop the running command: Ctrl-C, or the pager's quit key when the
    /// device sits at an answered pager; then wait for the prompt within
    /// the grace period. `false` when it did not come back.
    async fn interrupt(
        &self,
        events: &mut mpsc::UnboundedReceiver<NetEvent>,
        cleaner: &mut Cleaner,
        collected: &mut Collected,
        forward: LineSink<'_>,
    ) -> bool {
        let grace_end = Instant::now() + self.timings.interrupt_grace;
        let key = if collected.at_pager {
            &self.profile.pager_quit
        } else {
            &self.profile.interrupt
        };
        if self.write_by(key.as_bytes(), grace_end).await.is_err() {
            return false;
        }
        matches!(
            self.read_until_prompt(events, cleaner, collected, grace_end, None, true, forward)
                .await,
            ReadEnd::Prompt
        )
    }

    /// Whether the last confirmed prompt is the profile's privileged one.
    fn is_privileged(&self) -> bool {
        let Some(spec) = &self.profile.enable else {
            return false;
        };
        self.last_prompt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_deref()
            .is_some_and(|p| spec.privileged_prompt.is_match(p))
    }

    /// Enter privileged mode: send the enable command, answer the password
    /// prompt with `secret`, and check that the privileged prompt appears.
    /// The secret never reaches a log, an error or the returned output.
    async fn enable(&self, secret: &str) -> Result<()> {
        let spec = self.profile.enable.as_ref().ok_or_else(|| {
            CoreError::Other(format!(
                "network profile `{}` has no privileged mode to enter",
                self.profile.name
            ))
        })?;
        let _guard = self.run_lock.lock().await;
        let mut events = self.events.lock().await;
        if let Err(e) = self.drain_stale(&mut events) {
            if !matches!(e, CoreError::ConnectionLost(_)) {
                drop(events);
                self.close().await;
            }
            return Err(e);
        }
        if self.is_privileged() {
            return Ok(());
        }
        let deadline = Instant::now().checked_add(self.timings.command).ok_or_else(|| {
            CoreError::Config("command_timeout is too large to be represented".into())
        })?;
        let mut in_flight = InFlightGuard {
            dead: &self.dead,
            armed: true,
        };
        let line = format!("{}{}", spec.command, self.profile.line_ending);
        if self.write_by(line.as_bytes(), deadline).await.is_err() {
            drop(events);
            self.close().await;
            return Err(CoreError::Other(
                "could not send the enable command; the session was closed".into(),
            ));
        }

        // Either a password prompt or (no password configured) a prompt.
        let mut cleaner = Cleaner::default();
        let mut collected = Collected::default();
        // A device prompt ends the negotiation only once it settles: the
        // echo can start with a reprinted prompt (`core-sw1>` then
        // `enable`, `Password:` in later packets).
        let mut prompt_until: Option<Instant> = None;
        let asked = loop {
            let wake = prompt_until.map_or(deadline, |p| p.min(deadline));
            let event = tokio::select! {
                ev = events.recv() => ev,
                _ = tokio::time::sleep_until(wake.into()) => {
                    if prompt_until.is_some() {
                        break false;
                    }
                    None
                }
            };
            match event {
                Some(NetEvent::Data(bytes)) => {
                    self.stats.took(bytes.len());
                    cleaner.feed(&bytes, &mut collected.text);
                    let tail = last_line(&collected.text);
                    if spec.password_prompt.is_match(tail) {
                        break true;
                    }
                    prompt_until = self
                        .profile
                        .is_prompt(tail)
                        .then(|| Instant::now() + PROMPT_SETTLE_NEW);
                }
                Some(NetEvent::Closed) | None => {
                    drop(events);
                    self.close().await;
                    return Err(CoreError::Other(
                        "no password prompt or device prompt after the enable command; the session \
                         was closed"
                            .into(),
                    ));
                }
            }
        };
        if asked {
            let answer = zeroize::Zeroizing::new(format!("{secret}{}", self.profile.line_ending));
            if self.write_by(answer.as_bytes(), deadline).await.is_err() {
                drop(events);
                self.close().await;
                return Err(CoreError::Other("could not send the enable secret".into()));
            }
            collected = Collected::default();
        }
        // Confirm whatever prompt comes back (already on screen when no
        // password was asked), then judge it.
        let end = self
            .read_until_prompt(&mut events, &mut cleaner, &mut collected, deadline, None, false, &mut |_| {})
            .await;
        if !matches!(end, ReadEnd::Prompt) {
            drop(events);
            self.close().await;
            return Err(CoreError::Other(
                "the device did not return to a prompt after enable; the session was closed".into(),
            ));
        }
        in_flight.armed = false;
        if self.is_privileged() {
            return Ok(());
        }
        // The device's own message (`% Access denied`, `% Bad secrets`) —
        // never the secret, which is masked should a device echo it.
        let said = collected
            .text
            .lines()
            .filter(|l| self.profile.is_error(l.trim_start()))
            .map(|l| if secret.is_empty() { l.to_string() } else { l.replace(secret, "‹secret›") })
            .collect::<Vec<_>>()
            .join("; ");
        Err(CoreError::Other(if said.is_empty() {
            "enable failed: the device did not reach privileged mode".into()
        } else {
            format!("enable failed: {said}")
        }))
    }

    /// Mark the session dead and disconnect.
    async fn close(&self) {
        self.dead.store(true, Ordering::Relaxed);
        self.shutdown.cancel();
        if let Some(handle) = self.handle.lock().await.take() {
            // Graceful when the client task can take the message; bounded
            // when it cannot (its queue full behind a peer that stopped
            // reading), in which case dropping the handle releases it.
            let disconnect = handle.disconnect(Disconnect::ByApplication, "", "English");
            if tokio::time::timeout(DISCONNECT_TIMEOUT, disconnect).await.is_err() {
                warn!("network device: disconnect did not go out in time; dropping the connection");
            }
        }
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }
}

impl Drop for NetSession {
    /// A session dropped without `close()` (abandoned startup, executor
    /// dropped mid-run) still stops its bridge task.
    fn drop(&mut self) {
        self.shutdown.cancel();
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

/// Pass every completed line of `collected` not yet emitted to `on_line`.
fn emit_lines(collected: &mut Collected, on_line: LineSink<'_>) {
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
    profile: Arc<CompiledProfile>,
    first: bool,
}

impl EchoFilter {
    fn new(command: &str, profile: Arc<CompiledProfile>) -> Self {
        Self {
            command: command.trim().to_string(),
            profile,
            first: true,
        }
    }

    /// `false` for the echo line, `true` for real output.
    fn pass(&mut self, line: &str) -> bool {
        if std::mem::take(&mut self.first) {
            return !is_echo(line, &self.command, &self.profile);
        }
        true
    }
}

/// Whether `line` is the device's echo of `command`: the command itself,
/// or the command after a prompt the device reprinted. A line that merely
/// ends with the command (`Last command: show clock`) is output.
fn is_echo(line: &str, command: &str, profile: &CompiledProfile) -> bool {
    let line = line.trim();
    if line == command {
        return true;
    }
    match line.strip_suffix(command) {
        Some(prefix) if !command.is_empty() => profile.is_prompt(prefix),
        _ => false,
    }
}

/// The final output of a command: echo line and prompt line removed,
/// trailing whitespace trimmed per line, leading and trailing blank lines
/// dropped.
fn finish_output(text: &str, command: &str, profile: &CompiledProfile) -> String {
    // The last line is the prompt (or whatever stopped the read).
    let body = match text.rfind('\n') {
        Some(p) => &text[..p],
        None => "",
    };
    let mut lines: Vec<&str> = body.split('\n').map(str::trim_end).collect();
    if lines.first().is_some_and(|l| is_echo(l, command.trim(), profile)) {
        lines.remove(0);
    }
    lines.retain(|l| !profile.is_strip(l.trim()));
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Append the profile's login suffix (RouterOS terminal options) to the SSH
/// user name, once.
fn apply_login_suffix(target: &mut SshTarget, profile: &PromptProfile) {
    if let Some(suffix) = &profile.login_suffix {
        if !target.user.ends_with(suffix.as_str()) {
            target.user.push_str(suffix);
        }
    }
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
/// - `cancel` stops every command requested before it (running, queued or
///   just returned by `run_streaming` — such a command is not sent at all
///   if the cancel comes before it is queued for the device, otherwise it
///   is interrupted), never a later one: the command sends
///   the profile's interrupt (or the pager's quit key), waits for the
///   prompt and resyncs; if the device does not come back in a few seconds
///   the session is dropped. It takes no lock a running command holds.
/// - A timeout interrupts the command the same way and fails it.
/// - A link lost before a command is written is reconnected and the command
///   retried once (when `auto_reconnect` is on, streaming included); a link
///   lost after that is reported as an unknown outcome and never retried —
///   the next command reconnects.
pub struct PromptExecutor {
    inner: Arc<Inner>,
}

struct Inner {
    connector: Box<dyn NetConnector>,
    profile: Arc<CompiledProfile>,
    timings: NetTimings,
    auto_reconnect: bool,
    session: StdMutex<Option<Arc<NetSession>>>,
    /// Serialises (re)connects and `close`.
    connect_lock: Mutex<()>,
    cancel: CancelState,
}

impl PromptExecutor {
    /// Connect to `target` over SSH (host key verified as for
    /// [`SshExecutor`](crate::SshExecutor)), open a PTY shell, wait for the
    /// prompt of `profile` and run its setup commands.
    ///
    /// `secrets` supplies the SSH password for `SshAuth::Password` when the
    /// target has none set.
    pub async fn connect(
        mut target: SshTarget,
        profile: PromptProfile,
        cfg: SshTransportConfig,
        secrets: Arc<dyn SecretProvider>,
    ) -> Result<Self> {
        apply_login_suffix(&mut target, &profile);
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
        if Instant::now().checked_add(timings.command).is_none() {
            return Err(CoreError::Config(
                "command_timeout is too large to be represented".into(),
            ));
        }
        let exec = Self {
            inner: Arc::new(Inner {
                connector,
                profile: Arc::new(profile.compile()?),
                timings,
                auto_reconnect,
                session: StdMutex::new(None),
                connect_lock: Mutex::new(()),
                cancel: CancelState::new(),
            }),
        };
        exec.inner.ensure_session().await?;
        Ok(exec)
    }

    /// Enter privileged mode (Cisco `enable`) — an explicit user action,
    /// never something the agent does on its own. The enable secret is
    /// looked up as `secret_name` in `secrets` (off the async runtime, as
    /// the provider may block), sent to the device's password prompt and
    /// dropped; it never appears in a log, an error or command output.
    /// Succeeds without sending anything if the session is already
    /// privileged. A reconnect starts unprivileged again: privileged mode is
    /// not restored automatically.
    pub async fn enable(&self, secrets: Arc<dyn SecretProvider>, secret_name: &str) -> Result<()> {
        if self.inner.profile.enable.is_none() {
            return Err(CoreError::Other(format!(
                "network profile `{}` has no privileged mode to enter",
                self.inner.profile.name
            )));
        }
        let session = self.inner.ensure_session().await?;
        if session.is_privileged() {
            return Ok(());
        }
        let name = secret_name.to_string();
        let secret = tokio::task::spawn_blocking(move || secrets.get(&name))
            .await
            .map_err(|e| CoreError::Other(format!("enable secret lookup failed: {e}")))??;
        let secret = zeroize::Zeroizing::new(secret);
        session.enable(&secret).await
    }

    /// Whether the session is in privileged mode (its last prompt is the
    /// profile's privileged prompt). `false` without a session.
    pub fn is_privileged(&self) -> bool {
        self.inner.current().is_some_and(|s| !s.is_dead() && s.is_privileged())
    }

    /// Whether `command` changes the device's stored state per the
    /// profile's destructive patterns (Junos `commit`, Cisco
    /// `write memory`). Such commands always need confirmation.
    pub fn is_destructive(&self, command: &str) -> bool {
        self.inner.profile.destructive.iter().any(|r| r.is_match(command.trim()))
    }

    /// Run the profile's read-only identify command and parse the device's
    /// model and version (for the status bar). `Ok(None)` when the profile
    /// has no identify command. The command goes through the executor like
    /// any other, so a caller that gates commands should treat it as the
    /// read-only command it is.
    pub async fn identify(&self) -> Result<Option<DeviceInfo>> {
        use crate::CommandExecutor;
        let Some(spec) = &self.inner.profile.identify else {
            return Ok(None);
        };
        let result = self.run(&spec.command).await?;
        if !result.stderr.is_empty() {
            return Err(CoreError::Other(format!(
                "`{}` failed on the device: {}",
                spec.command, result.stderr
            )));
        }
        Ok(Some(spec.parse(&result.stdout)))
    }

    /// The identify command of the profile, if any.
    pub fn identify_command(&self) -> Option<&str> {
        self.inner.profile.identify.as_ref().map(|i| i.command.as_str())
    }

    /// How configuration changes take effect on this device.
    pub fn config_model(&self) -> &ConfigModel {
        &self.inner.profile.config_model
    }

    /// Name of the profile this executor drives.
    pub fn profile_name(&self) -> &str {
        &self.inner.profile.name
    }

    /// Disconnect. The next command reconnects. Waits for a reconnect in
    /// progress, so a session it was about to publish is closed too.
    pub async fn close(&self) -> Result<()> {
        let _guard = self.inner.connect_lock.lock().await;
        if let Some(session) = self.inner.take_session() {
            session.close().await;
        }
        Ok(())
    }
}

impl Inner {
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
            NetSession::start(link, self.profile.clone(), self.timings, &self.cancel).await?,
        );
        *self.session.lock().unwrap_or_else(|p| p.into_inner()) = Some(session.clone());
        Ok(session)
    }

    /// Run `command`, reconnecting and retrying once if the link was found
    /// dead before the command was written (nothing was emitted then).
    async fn run_with_retry(
        &self,
        command: &str,
        ticket: CommandTicket,
        mut on_line: Option<LineSink<'_>>,
    ) -> Result<CommandResult> {
        // The retry needs its own receiver on the same id.
        let retry_ticket = CommandTicket {
            id: ticket.id,
            rx: ticket.rx.clone(),
        };
        let session = self.ensure_session().await?;
        let first = session.run(command, ticket, on_line.as_mut().map(|f| &mut **f as LineSink<'_>)).await;
        match first {
            Err(CoreError::ConnectionLost(reason)) if self.auto_reconnect => {
                info!(%reason, profile = %self.profile.name, "network device link lost before dispatch; reconnecting once");
                let session = self.ensure_session().await?;
                session.run(command, retry_ticket, on_line).await
            }
            other => other,
        }
    }
}

#[async_trait::async_trait]
impl crate::CommandExecutor for PromptExecutor {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        let ticket = self.inner.cancel.register();
        self.inner.run_with_retry(command, ticket, None).await
    }

    async fn run_streaming(&self, command: &str) -> Result<mpsc::Receiver<StreamEvent>> {
        // Registered before the receiver is returned: a cancel issued right
        // after this call still stops the command.
        let ticket = self.inner.cancel.register();
        let (tx, rx) = mpsc::channel(64);
        // Lines go through an unbounded hop so a slow consumer never loses
        // output and never stalls the device read; the forwarder delivers in
        // order, the final events included.
        // The backlog is capped like the device queue: past it lines are
        // no longer kept, and the reader is told at the end that its stream
        // was cut, rather than memory growing behind a stalled reader.
        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<StreamEvent>();
        let backlog = Arc::new(AtomicUsize::new(0));
        let fwd_backlog = backlog.clone();
        tokio::spawn(async move {
            while let Some(ev) = line_rx.recv().await {
                if let StreamEvent::Stdout(ref l) = ev {
                    fwd_backlog.fetch_sub(l.len(), Ordering::SeqCst);
                }
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        let inner = self.inner.clone();
        let command = command.to_string();
        tokio::spawn(async move {
            let out = line_tx.clone();
            let dropped = Arc::new(AtomicUsize::new(0));
            let dropped_in = dropped.clone();
            let mut on_line = move |l: &str| {
                let line = format!("{l}\n");
                if dropped_in.load(Ordering::SeqCst) > 0
                    || backlog.load(Ordering::SeqCst) + line.len() > MAX_QUEUED_BYTES
                {
                    dropped_in.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                backlog.fetch_add(line.len(), Ordering::SeqCst);
                let _ = out.send(StreamEvent::Stdout(line));
            };
            let result = inner.run_with_retry(&command, ticket, Some(&mut on_line)).await;
            let cut = dropped.load(Ordering::SeqCst);
            if cut > 0 {
                let _ = line_tx.send(StreamEvent::Stderr(format!(
                    "stream cut: the reader fell more than {} MiB behind; {cut} lines were not delivered\n",
                    MAX_QUEUED_BYTES / (1024 * 1024)
                )));
            }
            match result {
                Ok(result) => {
                    if !result.stderr.is_empty() {
                        let _ = line_tx.send(StreamEvent::Stderr(format!("{}\n", result.stderr)));
                    }
                }
                Err(e) => {
                    let _ = line_tx.send(StreamEvent::Stderr(format!("{e}\n")));
                }
            }
            let _ = line_tx.send(StreamEvent::Exit(None));
        });
        Ok(rx)
    }

    async fn cancel(&self) -> Result<()> {
        self.inner.cancel.cancel_all_registered();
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
    use filar_core::NetVendor;
    use std::sync::atomic::AtomicUsize;

    // ── Vendor fixtures (#714) ───────────────────────────────
    //
    // Device transcripts in `src/net/fixtures/`, kept with `\n` line ends in
    // the repository and sent as the device's `\r\n`.

    fn fixture(path: &str) -> Vec<u8> {
        let raw = match path {
            "ios/banner" => include_str!("net/fixtures/ios/banner.txt"),
            "ios/terminal_length" => include_str!("net/fixtures/ios/terminal_length.txt"),
            "ios/show_version" => include_str!("net/fixtures/ios/show_version.txt"),
            "ios/invalid_input" => include_str!("net/fixtures/ios/invalid_input.txt"),
            "ios/ambiguous" => include_str!("net/fixtures/ios/ambiguous.txt"),
            "ios/enable_password_prompt" => include_str!("net/fixtures/ios/enable_password_prompt.txt"),
            "ios/enable_ok" => include_str!("net/fixtures/ios/enable_ok.txt"),
            "ios/enable_denied" => include_str!("net/fixtures/ios/enable_denied.txt"),
            "ios/show_run_page1" => include_str!("net/fixtures/ios/show_run_page1.txt"),
            "ios/show_run_page2" => include_str!("net/fixtures/ios/show_run_page2.txt"),
            "nxos/banner" => include_str!("net/fixtures/nxos/banner.txt"),
            "nxos/terminal_length" => include_str!("net/fixtures/nxos/terminal_length.txt"),
            "nxos/show_version" => include_str!("net/fixtures/nxos/show_version.txt"),
            "nxos/invalid_command" => include_str!("net/fixtures/nxos/invalid_command.txt"),
            "junos/banner" => include_str!("net/fixtures/junos/banner.txt"),
            "junos/screen_length" => include_str!("net/fixtures/junos/screen_length.txt"),
            "junos/show_version" => include_str!("net/fixtures/junos/show_version.txt"),
            "junos/syntax_error" => include_str!("net/fixtures/junos/syntax_error.txt"),
            "junos/configure" => include_str!("net/fixtures/junos/configure.txt"),
            "junos/set_host_name" => include_str!("net/fixtures/junos/set_host_name.txt"),
            "junos/show_compare" => include_str!("net/fixtures/junos/show_compare.txt"),
            "junos/show_route_page1" => include_str!("net/fixtures/junos/show_route_page1.txt"),
            "junos/show_route_page2" => include_str!("net/fixtures/junos/show_route_page2.txt"),
            "routeros/banner" => include_str!("net/fixtures/routeros/banner.txt"),
            "routeros/system_resource" => include_str!("net/fixtures/routeros/system_resource.txt"),
            "routeros/ip_address_print" => include_str!("net/fixtures/routeros/ip_address_print.txt"),
            "routeros/bad_command" => include_str!("net/fixtures/routeros/bad_command.txt"),
            "routeros/no_such_item" => include_str!("net/fixtures/routeros/no_such_item.txt"),
            "routeros/input_mismatch" => include_str!("net/fixtures/routeros/input_mismatch.txt"),
            "routeros/log_print_page1" => include_str!("net/fixtures/routeros/log_print_page1.txt"),
            "routeros/log_print_page2" => include_str!("net/fixtures/routeros/log_print_page2.txt"),
            "routeros/menu_prompt" => include_str!("net/fixtures/routeros/menu_prompt.txt"),
            "routeros/menu_print" => include_str!("net/fixtures/routeros/menu_print.txt"),
            other => panic!("no fixture {other}"),
        };
        let mut out = String::with_capacity(raw.len() + 64);
        let mut prev = '\0';
        for c in raw.chars() {
            if c == '\n' && prev != '\r' {
                out.push('\r');
            }
            out.push(c);
            prev = c;
        }
        out.into_bytes()
    }

    /// A device that answers each input with fixtures, by exact input.
    async fn fixture_device(
        vendor: NetVendor,
        banner: &str,
        script: Vec<(&'static str, Vec<&'static str>)>,
    ) -> Harness {
        let script: Vec<(String, Vec<Vec<u8>>)> = script
            .into_iter()
            .map(|(input, files)| (input.to_string(), files.into_iter().map(fixture).collect()))
            .collect();
        let connects = Arc::new(AtomicUsize::new(0));
        let inputs = Arc::new(StdMutex::new(Vec::new()));
        let last_io = Arc::new(StdMutex::new(None));
        let connector = MockConnector {
            respond: Arc::new(move |input, _| {
                match script.iter().find(|(i, _)| i == input) {
                    Some((_, chunks)) => DeviceAction::Print(chunks.clone()),
                    None => DeviceAction::Silent,
                }
            }),
            banner: String::from_utf8(fixture(banner)).unwrap(),
            connects: connects.clone(),
            inputs: inputs.clone(),
            last_io: last_io.clone(),
        };
        let timings = NetTimings {
            command: Duration::from_secs(3),
            initial_prompt: Duration::from_secs(2),
            interrupt_grace: Duration::from_millis(300),
        };
        let profile = PromptProfile::for_vendor(vendor);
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

    /// A secret provider holding one secret.
    struct OneSecret(&'static str, &'static str);

    impl SecretProvider for OneSecret {
        fn get(&self, name: &str) -> Result<String> {
            if name == self.0 {
                Ok(self.1.to_string())
            } else {
                Err(CoreError::Secret(name.to_string()))
            }
        }
        fn secret_names(&self) -> Vec<String> {
            vec![self.0.to_string()]
        }
    }

    #[tokio::test]
    async fn ios_fixture_prompt_output_and_errors() {
        let h = fixture_device(
            NetVendor::Ios,
            "ios/banner",
            vec![
                ("terminal length 0\n", vec!["ios/terminal_length"]),
                ("show version\n", vec!["ios/show_version"]),
                ("show interfaces stauts\n", vec!["ios/invalid_input"]),
                ("sh i\n", vec!["ios/ambiguous"]),
            ],
        )
        .await;
        let r = h.exec.run("show version").await.unwrap();
        assert!(r.stdout.starts_with("Cisco IOS Software, C2960"), "{}", r.stdout);
        assert!(r.stdout.ends_with("c2960-lanbasek9-mz.150-2.SE11.bin\""), "{}", r.stdout);
        assert_eq!(r.stderr, "");
        let r = h.exec.run("show interfaces stauts").await.unwrap();
        assert_eq!(r.stderr, "% Invalid input detected at '^' marker.");
        let r = h.exec.run("sh i").await.unwrap();
        assert_eq!(r.stderr, "% Ambiguous command:  \"sh i\"");
        assert_eq!(h.inputs.lock().unwrap()[0], "terminal length 0\n", "pager off first");
    }

    #[tokio::test]
    async fn ios_fixture_pager_with_backspace_erasure() {
        let h = fixture_device(
            NetVendor::Ios,
            "ios/banner",
            vec![
                ("terminal length 0\n", vec!["ios/terminal_length"]),
                ("show running-config\n", vec!["ios/show_run_page1"]),
                (" ", vec!["ios/show_run_page2"]),
            ],
        )
        .await;
        let r = h.exec.run("show running-config").await.unwrap();
        assert!(r.stdout.contains("no service pad\nhostname core-sw1\n!\nend"), "{}", r.stdout);
        assert!(!r.stdout.contains("More"), "{}", r.stdout);
    }

    #[tokio::test]
    async fn ios_fixture_enable_uses_the_provider_secret_only_on_request() {
        let h = fixture_device(
            NetVendor::Ios,
            "ios/banner",
            vec![
                ("terminal length 0\n", vec!["ios/terminal_length"]),
                ("enable\n", vec!["ios/enable_password_prompt"]),
                ("en-s3cret\n", vec!["ios/enable_ok"]),
                ("show version\n", vec!["ios/show_version"]),
            ],
        )
        .await;
        // Nothing privileged happens by itself.
        h.exec.run("show version").await.unwrap();
        assert!(!h.exec.is_privileged());
        assert!(!h.inputs.lock().unwrap().iter().any(|i| i.starts_with("enable")));

        let secrets: Arc<dyn SecretProvider> = Arc::new(OneSecret("core-sw1-enable", "en-s3cret"));
        h.exec.enable(secrets.clone(), "core-sw1-enable").await.unwrap();
        assert!(h.exec.is_privileged());
        let sent = h.inputs.lock().unwrap().len();
        // Already privileged: nothing is sent again.
        h.exec.enable(secrets, "core-sw1-enable").await.unwrap();
        assert_eq!(h.inputs.lock().unwrap().len(), sent);
    }

    #[tokio::test]
    async fn ios_fixture_enable_denied_reports_the_device_not_the_secret() {
        let h = fixture_device(
            NetVendor::Ios,
            "ios/banner",
            vec![
                ("terminal length 0\n", vec!["ios/terminal_length"]),
                ("enable\n", vec!["ios/enable_password_prompt"]),
                ("wrong-s3cret\n", vec!["ios/enable_denied"]),
            ],
        )
        .await;
        let secrets: Arc<dyn SecretProvider> = Arc::new(OneSecret("core-sw1-enable", "wrong-s3cret"));
        let err = h.exec.enable(secrets, "core-sw1-enable").await.unwrap_err().to_string();
        assert!(err.contains("% Access denied"), "{err}");
        assert!(!err.contains("wrong-s3cret"), "{err}");
        assert!(!h.exec.is_privileged());

        let missing: Arc<dyn SecretProvider> = Arc::new(OneSecret("other", "x"));
        assert!(h.exec.enable(missing, "core-sw1-enable").await.is_err());
    }

    #[tokio::test]
    async fn profiles_without_privileged_mode_refuse_enable() {
        let h = fixture_device(
            NetVendor::Nxos,
            "nxos/banner",
            vec![("terminal length 0\n", vec!["nxos/terminal_length"])],
        )
        .await;
        let secrets: Arc<dyn SecretProvider> = Arc::new(OneSecret("x", "y"));
        let err = h.exec.enable(secrets, "x").await.unwrap_err().to_string();
        assert!(err.contains("no privileged mode"), "{err}");
        assert_eq!(h.inputs.lock().unwrap().len(), 1, "nothing but the setup command was sent");
    }

    #[tokio::test]
    async fn nxos_fixture_prompt_output_and_errors() {
        let h = fixture_device(
            NetVendor::Nxos,
            "nxos/banner",
            vec![
                ("terminal length 0\n", vec!["nxos/terminal_length"]),
                ("show version\n", vec!["nxos/show_version"]),
                ("show interfaces brief\n", vec!["nxos/invalid_command"]),
            ],
        )
        .await;
        let r = h.exec.run("show version").await.unwrap();
        assert!(r.stdout.contains("NXOS: version 9.3(10)"), "{}", r.stdout);
        assert_eq!(r.stderr, "");
        let r = h.exec.run("show interfaces brief").await.unwrap();
        assert_eq!(r.stderr, "% Invalid command at '^' marker.");
    }

    #[tokio::test]
    async fn junos_fixture_prompt_noise_and_errors() {
        let h = fixture_device(
            NetVendor::Junos,
            "junos/banner",
            vec![
                ("set cli screen-length 0\n", vec!["junos/screen_length"]),
                ("show version\n", vec!["junos/show_version"]),
                ("show bogus\n", vec!["junos/syntax_error"]),
            ],
        )
        .await;
        let r = h.exec.run("show version").await.unwrap();
        assert_eq!(r.stdout, "Hostname: mx1\nModel: mx204\nJunos: 21.4R3-S5.4");
        let r = h.exec.run("show bogus").await.unwrap();
        assert_eq!(r.stderr, "syntax error, expecting <command>.");
        assert!(!r.stdout.contains("{master:0}"));
    }

    #[tokio::test]
    async fn junos_fixture_candidate_compare_and_commit_is_destructive() {
        let h = fixture_device(
            NetVendor::Junos,
            "junos/banner",
            vec![
                ("set cli screen-length 0\n", vec!["junos/screen_length"]),
                ("configure\n", vec!["junos/configure"]),
                ("set system host-name mx1-new\n", vec!["junos/set_host_name"]),
                ("show | compare\n", vec!["junos/show_compare"]),
            ],
        )
        .await;
        let ConfigModel::Candidate { enter, compare, commit, .. } = h.exec.config_model().clone() else {
            panic!("Junos uses a candidate configuration");
        };
        let r = h.exec.run(&enter).await.unwrap();
        assert!(r.stdout.starts_with("Entering configuration mode"), "{}", r.stdout);
        h.exec.run("set system host-name mx1-new").await.unwrap();
        let diff = h.exec.run(&compare).await.unwrap();
        assert!(
            diff.stdout.starts_with("[edit system]\n-  host-name mx1;\n+  host-name mx1-new;"),
            "{}",
            diff.stdout
        );
        assert_eq!(diff.stderr, "");
        assert!(h.exec.is_destructive(&commit));
        assert!(!h.exec.is_destructive(&compare));
    }

    #[tokio::test]
    async fn junos_fixture_pager_erased_with_carriage_returns() {
        let h = fixture_device(
            NetVendor::Junos,
            "junos/banner",
            vec![
                ("set cli screen-length 0\n", vec!["junos/screen_length"]),
                ("show route\n", vec!["junos/show_route_page1"]),
                (" ", vec!["junos/show_route_page2"]),
            ],
        )
        .await;
        let r = h.exec.run("show route").await.unwrap();
        assert!(
            r.stdout.ends_with("0.0.0.0/0          *[Static/5] 30w2d 01:12:44\n                    >  to 10.0.0.1 via xe-0/0/0.0"),
            "{:?}",
            r.stdout
        );
    }

    #[tokio::test]
    async fn carriage_return_erasure_keeps_text_before_a_mid_line_pager() {
        let pages = Arc::new(AtomicUsize::new(0));
        let h = harness(move |input, _| match (input, pages.fetch_add(1, Ordering::SeqCst)) {
            ("show x\n", _) => print(&["show x\r\nfirst\r\nlast item--More--"]),
            (_, _) => print(&["\r        \r\nnext\r\nR1#"]),
        })
        .await;
        assert_eq!(h.exec.run("show x").await.unwrap().stdout, "first\nlast item\nnext");
    }

    #[tokio::test]
    async fn enable_waits_for_a_prompt_prefixed_echo_to_reach_the_password_prompt() {
        let mut profile = PromptProfile::for_vendor(NetVendor::Ios);
        profile.setup_commands.clear();
        let connector = MockConnector {
            respond: Arc::new(|input, _| match input {
                "enable\n" => DeviceAction::PrintDelayed(vec![
                    (0, b"core-sw1>".to_vec()),
                    (30, b"enable\r\nPassword: ".to_vec()),
                ]),
                "s3cret\n" => print(&["\r\ncore-sw1#"]),
                _ => DeviceAction::Silent,
            }),
            banner: "core-sw1>".into(),
            connects: Arc::new(AtomicUsize::new(0)),
            inputs: Arc::new(StdMutex::new(Vec::new())),
            last_io: Arc::new(StdMutex::new(None)),
        };
        let timings = NetTimings {
            command: Duration::from_secs(3),
            initial_prompt: Duration::from_secs(1),
            interrupt_grace: Duration::from_millis(200),
        };
        let exec = PromptExecutor::with_connector(Box::new(connector), &profile, timings, true)
            .await
            .unwrap();
        let secrets: Arc<dyn SecretProvider> = Arc::new(OneSecret("en", "s3cret"));
        exec.enable(secrets, "en").await.unwrap();
        assert!(exec.is_privileged());
    }

    #[tokio::test]
    async fn routeros_fixture_print_errors_and_identify() {
        let h = fixture_device(
            NetVendor::Routeros,
            "routeros/banner",
            vec![
                ("/ip address print\r\n", vec!["routeros/ip_address_print"]),
                ("/system resource print\r\n", vec!["routeros/system_resource"]),
                ("/ip adress print\r\n", vec!["routeros/bad_command"]),
                ("/interface disable ether9\r\n", vec!["routeros/no_such_item"]),
                ("/interface print where type=foo\r\n", vec!["routeros/input_mismatch"]),
            ],
        )
        .await;
        // No setup command: the pager is off through the login suffix.
        assert!(h.inputs.lock().unwrap().is_empty());
        let r = h.exec.run("/ip address print").await.unwrap();
        assert!(r.stdout.starts_with("Flags: D - DYNAMIC"), "{}", r.stdout);
        assert!(r.stdout.ends_with("1 D 10.0.2.15/24     10.0.2.0      ether1"), "{}", r.stdout);
        assert_eq!(r.stderr, "");

        let info = h.exec.identify().await.unwrap().unwrap();
        assert_eq!(info.model.as_deref(), Some("CHR"));
        assert_eq!(info.version.as_deref(), Some("7.12.1 (stable)"));
        assert_eq!(h.exec.identify_command(), Some("/system resource print"));

        for (cmd, err) in [
            ("/ip adress print", "bad command name adress (line 1 column 5)"),
            ("/interface disable ether9", "no such item"),
            ("/interface print where type=foo", "input does not match any value of type"),
        ] {
            let r = h.exec.run(cmd).await.unwrap();
            assert_eq!(r.stderr, err, "{cmd}");
            assert_eq!(r.exit_code, None);
        }
        assert!(h.exec.is_destructive("/interface disable ether9"));
        assert!(!h.exec.is_destructive("/ip address print"));
        assert!(matches!(h.exec.config_model(), ConfigModel::SafeMode { .. }));
    }

    #[tokio::test]
    async fn routeros_fixture_pager_and_menu_prompt() {
        let h = fixture_device(
            NetVendor::Routeros,
            "routeros/banner",
            vec![
                ("/log print\r\n", vec!["routeros/log_print_page1"]),
                ("d", vec!["routeros/log_print_page2"]),
                ("/ip address\r\n", vec!["routeros/menu_prompt"]),
                ("print\r\n", vec!["routeros/menu_print"]),
            ],
        )
        .await;
        let r = h.exec.run("/log print").await.unwrap();
        assert!(r.stdout.ends_with("got IP address 10.0.2.15"), "{:?}", r.stdout);
        assert!(!r.stdout.contains("Q quit"), "{:?}", r.stdout);
        // Entering a menu changes the prompt on the same identity.
        assert_eq!(h.exec.run("/ip address").await.unwrap().stdout, "");
        let r = h.exec.run("print").await.unwrap();
        assert!(r.stdout.contains("192.168.88.1/24"), "{}", r.stdout);
    }

    #[test]
    fn identify_specs_parse_the_vendor_fixtures() {
        let text = |f: &str| String::from_utf8(fixture(f)).unwrap().replace('\r', "");
        for (vendor, file, model, version) in [
            (NetVendor::Ios, "ios/show_version", None, Some("15.0(2)SE11")),
            (NetVendor::Nxos, "nxos/show_version", Some("Nexus9000 C93180YC-EX"), Some("9.3(10)")),
            (NetVendor::Junos, "junos/show_version", Some("mx204"), Some("21.4R3-S5.4")),
            (NetVendor::Routeros, "routeros/system_resource", Some("CHR"), Some("7.12.1 (stable)")),
        ] {
            let spec = PromptProfile::for_vendor(vendor).identify.expect("identify spec");
            let info = spec.parse(&text(file));
            assert_eq!(info.model.as_deref(), model, "{vendor:?} model");
            assert_eq!(info.version.as_deref(), version, "{vendor:?} version");
        }
        let ios = PromptProfile::for_vendor(NetVendor::Iosxe).identify.unwrap();
        let info = ios.parse(
            "Cisco IOS XE Software, Version 17.09.04a\ncisco C9300-48P (X86) processor with 1419044K bytes of memory.\nModel Number                       : C9300-48P\n",
        );
        assert_eq!(info.version.as_deref(), Some("17.09.04a"));
        assert_eq!(info.model.as_deref(), Some("C9300-48P"));
    }

    #[tokio::test]
    async fn identify_without_a_spec_is_none() {
        let h = harness(|input, _| answer(input, "")).await;
        assert_eq!(h.exec.identify().await.unwrap(), None);
        assert!(h.inputs.lock().unwrap().is_empty());
    }

    #[test]
    fn login_suffix_is_appended_to_the_ssh_user_once() {
        let mut target = SshTarget {
            name: "rb".into(),
            host: "10.0.0.9".into(),
            port: 22,
            user: "admin".into(),
            auth: filar_core::SshAuth::Agent,
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        let routeros = PromptProfile::for_vendor(NetVendor::Routeros);
        apply_login_suffix(&mut target, &routeros);
        assert_eq!(target.user, "admin+ct511w4098h");
        apply_login_suffix(&mut target, &routeros);
        assert_eq!(target.user, "admin+ct511w4098h");
        let mut cisco = target.clone();
        cisco.user = "netops".into();
        apply_login_suffix(&mut cisco, &PromptProfile::for_vendor(NetVendor::Ios));
        assert_eq!(cisco.user, "netops");
    }

    #[test]
    fn bare_carriage_return_starts_the_line_over() {
        let mut c = Cleaner::default();
        let mut out = String::new();
        c.feed(b"progress 10%\rprogress 100%\r", &mut out);
        c.feed(b"\ndone\r\r\n", &mut out);
        assert_eq!(out, "progress 100%\ndone\n");
    }

    const PROMPT: &str = "R1#";

    /// A scripted device: answers each written line with `respond(line)`.
    /// Returns what to print; `None` closes the link.
    type Responder = Arc<dyn Fn(&str, &DeviceIo) -> DeviceAction + Send + Sync>;

    /// What the device does for one input.
    enum DeviceAction {
        /// Print these chunks (each a separate event).
        Print(Vec<Vec<u8>>),
        /// Print these chunks, each after its delay.
        PrintDelayed(Vec<(u64, Vec<u8>)>),
        /// Print nothing (hang).
        Silent,
        /// Close the link.
        Close,
    }

    /// The test's handle on a device link.
    struct DeviceIo {
        events: EventQueue,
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
        last_io: Arc<StdMutex<Option<EventQueue>>>,
    }

    #[async_trait::async_trait]
    impl NetConnector for MockConnector {
        async fn connect(&self) -> Result<NetLink> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            let (writer, mut write_rx) = mpsc::channel::<Vec<u8>>(16);
            let (event_tx, events, stats) = EventQueue::new();
            *self.last_io.lock().unwrap() = Some(event_tx.clone());
            event_tx.push_data(self.banner.clone().into_bytes());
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
                                io.events.push_data(c);
                            }
                        }
                        DeviceAction::PrintDelayed(chunks) => {
                            for (ms, c) in chunks {
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                                io.events.push_data(c);
                            }
                        }
                        DeviceAction::Silent => {}
                        DeviceAction::Close => {
                            io.events.push_closed();
                            break;
                        }
                    }
                }
            });
            Ok(NetLink {
                writer,
                events,
                stats,
                handle: None,
                shutdown: CancellationToken::new(),
            })
        }
    }

    struct Harness {
        exec: Arc<PromptExecutor>,
        connects: Arc<AtomicUsize>,
        inputs: Arc<StdMutex<Vec<String>>>,
        last_io: Arc<StdMutex<Option<EventQueue>>>,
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
    async fn timeout_interrupts_and_the_next_command_reconnects() {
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
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["ping 10.0.0.1\n", "\u{3}"]);
        let r = h.exec.run("show clock").await.unwrap();
        assert_eq!(r.stdout, "ok");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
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
        assert_eq!(
            h.inputs.lock().unwrap().as_slice(),
            ["debug all\n", "\u{3}"],
        );
        // The interrupted session is not reused.
        h.exec.run("show clock").await.unwrap();
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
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
    async fn prompt_shaped_output_fragment_does_not_end_the_command() {
        let h = harness(|input, _| match input {
            "copy x\n" => DeviceAction::PrintDelayed(vec![
                (0, b"copy x\r\n50%".to_vec()),
                (100, b" done\r\nR1#".to_vec()),
            ]),
            "show x\n" => DeviceAction::PrintDelayed(vec![
                (0, b"show x\r\nR1#".to_vec()),
                (15, b" entries: 3\r\nR1#".to_vec()),
            ]),
            other => answer(other, ""),
        })
        .await;
        assert_eq!(h.exec.run("copy x").await.unwrap().stdout, "50% done");
        assert_eq!(h.exec.run("show x").await.unwrap().stdout, "R1# entries: 3");
    }

    #[tokio::test]
    async fn new_prompt_after_a_mode_change_is_accepted() {
        let h = harness(|input, _| match input {
            "configure terminal\n" => print(&["configure terminal\r\nR1(config)#"]),
            other => answer(other, ""),
        })
        .await;
        let r = h.exec.run("configure terminal").await.unwrap();
        assert_eq!(r.stdout, "");
    }

    #[tokio::test]
    async fn text_before_a_pager_marker_on_the_same_line_is_kept() {
        let pages = Arc::new(AtomicUsize::new(0));
        let h = harness(move |input, _| match (input, pages.fetch_add(1, Ordering::SeqCst)) {
            ("show x\n", _) => print(&["show x\r\nfirst\r\nlast item--More--"]),
            (_, _) => print(&["\r\nnext\r\nR1#"]),
        })
        .await;
        assert_eq!(h.exec.run("show x").await.unwrap().stdout, "first\nlast item\nnext");
    }

    #[tokio::test]
    async fn cancel_at_an_answered_pager_sends_quit_without_a_redraw() {
        let h = harness(|input, _| match input {
            "show log\n" => print(&["show log\r\nentry 1\r\n--More--"]),
            " " => DeviceAction::Silent,
            "q" => print(&["\r\nR1#"]),
            other => answer(other, ""),
        })
        .await;
        let exec = h.exec.clone();
        let run = tokio::spawn(async move { exec.run("show log").await });
        while h.inputs.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        h.exec.cancel().await.unwrap();
        let r = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r.stdout, "entry 1");
        assert_eq!(h.inputs.lock().unwrap().as_slice(), ["show log\n", " ", "q"]);
    }

    #[tokio::test]
    async fn setup_command_error_fails_the_connect() {
        let mut profile = PromptProfile::generic();
        profile.setup_commands = vec!["terminal length 0".into()];
        let connector = MockConnector {
            respond: Arc::new(|input, _| answer(input, "% Invalid input detected\r\n")),
            banner: PROMPT.to_string(),
            connects: Arc::new(AtomicUsize::new(0)),
            inputs: Arc::new(StdMutex::new(Vec::new())),
            last_io: Arc::new(StdMutex::new(None)),
        };
        let timings = NetTimings {
            command: Duration::from_secs(2),
            initial_prompt: Duration::from_millis(400),
            interrupt_grace: Duration::from_millis(100),
        };
        let err = PromptExecutor::with_connector(Box::new(connector), &profile, timings, true)
            .await
            .err()
            .expect("must fail");
        let err = err.to_string();
        assert!(err.contains("setup command `terminal length 0` failed"), "{err}");
        assert!(err.contains("% Invalid input"), "{err}");
    }

    #[tokio::test]
    async fn unrepresentable_command_timeout_is_a_config_error() {
        let connector = MockConnector {
            respond: Arc::new(|input, _| answer(input, "")),
            banner: PROMPT.into(),
            connects: Arc::new(AtomicUsize::new(0)),
            inputs: Arc::new(StdMutex::new(Vec::new())),
            last_io: Arc::new(StdMutex::new(None)),
        };
        let timings = NetTimings {
            command: Duration::MAX,
            initial_prompt: Duration::from_millis(400),
            interrupt_grace: Duration::from_millis(100),
        };
        let err = PromptExecutor::with_connector(Box::new(connector), &PromptProfile::generic(), timings, true)
            .await
            .err()
            .expect("must fail");
        assert!(matches!(err, CoreError::Config(ref m) if m.contains("command_timeout")), "{err:?}");
    }

    #[tokio::test]
    async fn echo_is_only_stripped_when_the_whole_line_is_the_command() {
        let h = harness(|input, _| match input {
            // No echo: the first line is real output that ends with the command.
            "show clock\n" => print(&["Last command: show clock\r\n12:00\r\nR1#"]),
            // Echo after a reprinted prompt.
            other => {
                let cmd = other.trim_end();
                DeviceAction::Print(vec![format!("R1#{cmd}\r\nok\r\nR1#").into_bytes()])
            }
        })
        .await;
        assert_eq!(
            h.exec.run("show clock").await.unwrap().stdout,
            "Last command: show clock\n12:00"
        );
        assert_eq!(h.exec.run("show users").await.unwrap().stdout, "ok");
    }

    #[tokio::test]
    async fn cancel_right_after_run_streaming_prevents_dispatch() {
        let h = harness(|input, _| answer(input, "ok\r\n")).await;
        let mut rx = h.exec.run_streaming("reload").await.unwrap();
        h.exec.cancel().await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(
            events.iter().any(|e| matches!(e, StreamEvent::Stderr(s) if s.contains("before it was sent"))),
            "{events:?}"
        );
        assert!(h.inputs.lock().unwrap().is_empty());
        // The cancel does not leak into the next command.
        assert_eq!(h.exec.run("show clock").await.unwrap().stdout, "ok");
    }

    #[tokio::test]
    async fn streaming_retries_once_when_the_link_died_while_idle() {
        let h = harness(|input, _| answer(input, "ok\r\n")).await;
        h.last_io.lock().unwrap().clone().unwrap().push_closed();
        let mut rx = h.exec.run_streaming("show clock").await.unwrap();
        let mut stdout = String::new();
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::Stdout(s) = ev {
                stdout.push_str(&s);
            }
        }
        assert_eq!(stdout, "ok\n");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn streaming_keeps_every_line_for_a_slow_reader() {
        let body: String = (0..500).map(|i| format!("line {i}\r\n")).collect();
        let h = harness(move |input, _| answer(input, &body)).await;
        let mut rx = h.exec.run_streaming("show big").await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut lines = 0;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, StreamEvent::Stdout(_)) {
                lines += 1;
            }
        }
        assert_eq!(lines, 500);
    }

    #[test]
    fn a_delayed_cancel_never_hits_a_later_command() {
        let state = CancelState::new();
        let a = state.register();
        state.cancel_all_registered();
        let b = state.register();
        assert!(a.is_cancelled());
        assert!(!b.is_cancelled());
    }

    #[test]
    fn event_queue_drops_output_past_its_cap_and_flags_it() {
        let (q, mut rx, stats) = EventQueue::new();
        assert!(q.push_data(vec![0; MAX_QUEUED_BYTES]));
        assert!(q.push_data(vec![0; 1]));
        assert!(stats.overflowed.load(Ordering::SeqCst));
        assert!(matches!(rx.try_recv(), Ok(NetEvent::Data(d)) if d.len() == MAX_QUEUED_BYTES));
        assert!(rx.try_recv().is_err(), "the overflowing chunk is not queued");
        q.push_closed();
        assert!(matches!(rx.try_recv(), Ok(NetEvent::Closed)));
    }

    #[test]
    fn cleaner_keeps_an_unfinished_char_after_an_invalid_byte() {
        let mut c = Cleaner::default();
        let mut out = String::new();
        c.feed(&[0xff, 0xc3], &mut out);
        c.feed(&[0xa9], &mut out);
        assert_eq!(out, "\u{fffd}é");
    }

    #[test]
    fn malformed_csi_drops_only_its_introducer() {
        let mut c = Cleaner::default();
        let mut out = String::new();
        c.feed(b"a\x1b[\x01bc", &mut out);
        assert_eq!(out, "abc");
    }

    #[tokio::test]
    async fn slow_prompt_shaped_fragment_of_another_host_does_not_end_the_command() {
        let h = harness(|input, _| match input {
            "copy x\n" => DeviceAction::PrintDelayed(vec![
                (0, b"copy x\r\n50%".to_vec()),
                (450, b" done\r\nR1#".to_vec()),
            ]),
            other => answer(other, ""),
        })
        .await;
        assert_eq!(h.exec.run("copy x").await.unwrap().stdout, "50% done");
    }

    #[test]
    fn prompt_base_is_the_host_name() {
        assert_eq!(prompt_base("R1#"), "R1");
        assert_eq!(prompt_base("R1(config-if)#"), "R1");
        assert_eq!(prompt_base("user@mx1>"), "user@mx1");
        assert_eq!(prompt_base("[admin@MikroTik] >"), "admin@MikroTik");
        assert_eq!(prompt_base("50%"), "50");
    }

    /// A link whose write queue is full from the start: every write waits.
    /// The device side pushes `script` events on its own timer.
    struct StuckConnector {
        script: Vec<(u64, Vec<u8>)>,
        writes: Arc<StdMutex<Option<mpsc::Receiver<Vec<u8>>>>>,
    }

    #[async_trait::async_trait]
    impl NetConnector for StuckConnector {
        async fn connect(&self) -> Result<NetLink> {
            let (writer, write_rx) = mpsc::channel::<Vec<u8>>(1);
            writer.try_send(b"filler".to_vec()).unwrap();
            // Keep the receiver alive and never read it.
            *self.writes.lock().unwrap() = Some(write_rx);
            let (queue, events, stats) = EventQueue::new();
            queue.push_data(PROMPT.as_bytes().to_vec());
            let script = self.script.clone();
            tokio::spawn(async move {
                for (ms, data) in script {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    queue.push_data(data);
                }
                // Keep the device side open.
                std::future::pending::<()>().await;
                drop(queue);
            });
            Ok(NetLink {
                writer,
                events,
                stats,
                handle: None,
                shutdown: CancellationToken::new(),
            })
        }
    }

    async fn stuck_exec(script: Vec<(u64, Vec<u8>)>) -> Arc<PromptExecutor> {
        let connector = StuckConnector {
            script,
            writes: Arc::new(StdMutex::new(None)),
        };
        let timings = NetTimings {
            command: Duration::from_secs(10),
            initial_prompt: Duration::from_millis(400),
            interrupt_grace: Duration::from_millis(200),
        };
        Arc::new(
            PromptExecutor::with_connector(Box::new(connector), &PromptProfile::generic(), timings, false)
                .await
                .expect("connect"),
        )
    }

    #[tokio::test]
    async fn cancel_while_the_command_waits_for_queue_room_sends_nothing() {
        let exec = stuck_exec(Vec::new()).await;
        let e = exec.clone();
        let run = tokio::spawn(async move { e.run("reload").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        exec.cancel().await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("cancel must not wait for the command deadline")
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("before it was sent"), "{err}");
    }

    #[tokio::test]
    async fn cancel_while_a_pager_reply_waits_for_queue_room_is_a_cancel_not_a_timeout() {
        // The command line itself cannot be queued either, so use a link
        // that accepts exactly the command and then stops reading.
        struct OneWrite;
        #[async_trait::async_trait]
        impl NetConnector for OneWrite {
            async fn connect(&self) -> Result<NetLink> {
                let (writer, mut write_rx) = mpsc::channel::<Vec<u8>>(1);
                let (queue, events, stats) = EventQueue::new();
                queue.push_data(PROMPT.as_bytes().to_vec());
                tokio::spawn(async move {
                    // Take the command, answer with two pager pages, then
                    // stop reading (the first reply fills the queue).
                    let _cmd = write_rx.recv().await;
                    queue.push_data(b"show run\r\nline 1\r\n--More--".to_vec());
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    queue.push_data(b"\r\nline 2\r\n--More--".to_vec());
                    std::future::pending::<()>().await;
                    drop(write_rx);
                });
                Ok(NetLink {
                    writer,
                    events,
                    stats,
                    handle: None,
                    shutdown: CancellationToken::new(),
                })
            }
        }
        let timings = NetTimings {
            command: Duration::from_secs(10),
            initial_prompt: Duration::from_millis(400),
            interrupt_grace: Duration::from_millis(200),
        };
        let exec = Arc::new(
            PromptExecutor::with_connector(Box::new(OneWrite), &PromptProfile::generic(), timings, false)
                .await
                .expect("connect"),
        );
        let e = exec.clone();
        let run = tokio::spawn(async move { e.run("show run").await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        exec.cancel().await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("cancel must not wait for the command deadline")
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("command interrupted"), "{err}");
    }

    #[tokio::test]
    async fn overflow_during_prompt_settling_fails_the_command() {
        let h = harness(|input, _| match input {
            "show x\n" => DeviceAction::PrintDelayed(vec![
                (0, b"show x\r\nR1#".to_vec()),
                (10, vec![b'a'; MAX_QUEUED_BYTES + 1]),
            ]),
            other => answer(other, ""),
        })
        .await;
        let err = h.exec.run("show x").await.unwrap_err();
        assert!(err.to_string().contains("incomplete"), "{err}");
    }

    #[tokio::test]
    async fn numeric_host_name_does_not_let_a_percent_fragment_pass() {
        let connector = MockConnector {
            respond: Arc::new(|input, _| match input {
                "copy x\n" => DeviceAction::PrintDelayed(vec![
                    (0, b"copy x\r\n50%".to_vec()),
                    (450, b" done\r\n50#".to_vec()),
                ]),
                other => {
                    let cmd = other.trim_end();
                    DeviceAction::Print(vec![format!("{cmd}\r\n50#").into_bytes()])
                }
            }),
            banner: "50#".into(),
            connects: Arc::new(AtomicUsize::new(0)),
            inputs: Arc::new(StdMutex::new(Vec::new())),
            last_io: Arc::new(StdMutex::new(None)),
        };
        let timings = NetTimings {
            command: Duration::from_secs(5),
            initial_prompt: Duration::from_millis(400),
            interrupt_grace: Duration::from_millis(200),
        };
        let exec = PromptExecutor::with_connector(Box::new(connector), &PromptProfile::generic(), timings, true)
            .await
            .unwrap();
        assert_eq!(exec.run("copy x").await.unwrap().stdout, "50% done");
    }

    #[test]
    fn prompt_char_changes_only_between_user_and_privileged_mode() {
        assert!(prompt_char_compatible(Some('#'), Some('#')));
        assert!(prompt_char_compatible(Some('>'), Some('#')));
        assert!(prompt_char_compatible(Some('#'), Some('>')));
        assert!(!prompt_char_compatible(Some('#'), Some('%')));
        assert_eq!(prompt_char("[admin@MikroTik] > "), Some('>'));
    }

    #[test]
    fn empty_data_is_not_queued_and_small_chunks_are_capped_by_count() {
        let (q, mut rx, stats) = EventQueue::new();
        assert!(q.push_data(Vec::new()));
        assert!(rx.try_recv().is_err(), "empty data is dropped");
        for _ in 0..MAX_QUEUED_EVENTS {
            assert!(q.push_data(vec![b'x']));
        }
        assert!(!stats.overflowed.load(Ordering::SeqCst));
        q.push_data(vec![b'x']);
        assert!(stats.overflowed.load(Ordering::SeqCst));
        assert_eq!(stats.events.load(Ordering::SeqCst), MAX_QUEUED_EVENTS);
        let _ = rx.try_recv();
        stats.took(1);
        assert_eq!(stats.events.load(Ordering::SeqCst), MAX_QUEUED_EVENTS - 1);
    }

    #[test]
    fn pager_marker_must_end_the_line() {
        let mut profile = PromptProfile::generic();
        profile.pager_patterns = vec!["--More--".into()];
        let p = profile.compile().unwrap();
        assert_eq!(p.pager_start("status: --More-- disabled"), None);
        assert_eq!(p.pager_start("last item--More--"), Some(9));
        assert_eq!(p.pager_start("--More-- "), Some(0));
    }

    #[test]
    fn terminal_strings_are_dropped_with_their_body() {
        let mut c = Cleaner::default();
        let mut out = String::new();
        c.feed(b"a\x1bPq#0;1\x1b", &mut out);
        c.feed(b"\\b\x1b_app\x1b\\c", &mut out);
        assert_eq!(out, "abc");
    }

    #[tokio::test]
    async fn pager_erasure_does_not_eat_output_before_the_marker() {
        for erase in [true, false] {
            let pages = Arc::new(AtomicUsize::new(0));
            let h = harness(move |input, _| match (input, pages.fetch_add(1, Ordering::SeqCst)) {
                ("show x\n", _) => print(&["show x\r\nlast item--More--"]),
                (_, _) => {
                    let erasure = if erase {
                        "\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}        \u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}\u{8}"
                    } else {
                        ""
                    };
                    DeviceAction::Print(vec![format!("{erasure}\r\nnext\r\nR1#").into_bytes()])
                }
            })
            .await;
            assert_eq!(
                h.exec.run("show x").await.unwrap().stdout,
                "last item\nnext",
                "erase = {erase}"
            );
        }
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
        io.push_closed();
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
            assert!(p.pager_start(pager).is_some(), "{pager}");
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
