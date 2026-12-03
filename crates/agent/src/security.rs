//! Security layer: command confirmation, destructive pattern detection,
//! and read-only command allowlist.
//!
//! The agent never executes a command without confirmation in the default
//! `Always` mode. Destructive commands are flagged with a warning, and the
//! confirmer can use this information to show extra warnings to the user.

use filar_core::{CommandConfirmMode, Result};

use crate::tools::ToolKind;

// ---------------------------------------------------------------------------
// CommandConfirmer trait
// ---------------------------------------------------------------------------

/// Trait for asking the user to confirm a command before execution.
///
/// Implementations:
/// - [`CliConfirmer`] — simple y/n prompt on stdin (Stage 5).
/// - (Future) TUI confirmer — ratatui dialog (Stage 6).
#[async_trait::async_trait]
pub trait CommandConfirmer: Send + Sync {
    /// Ask the user to confirm execution of `command`.
    ///
    /// Returns `Ok(true)` if the user approves, `Ok(false)` if they deny.
    async fn confirm(&self, command: &str, explanation: &str, destructive: bool) -> Result<bool>;

    /// Ask the user to confirm one stage of a canary fleet write over
    /// `hosts` (#704): one window that lists every host, from which the
    /// user may drop hosts.
    ///
    /// Returns the approved hosts — a subset of `hosts` — or `None` when the
    /// stage is denied. The default asks [`confirm`](Self::confirm) and
    /// approves all of `hosts` or none; a frontend that can exclude hosts
    /// overrides it.
    async fn confirm_hosts(
        &self,
        command: &str,
        explanation: &str,
        destructive: bool,
        hosts: &[String],
    ) -> Result<Option<Vec<String>>> {
        Ok(self
            .confirm(command, explanation, destructive)
            .await?
            .then(|| hosts.to_vec()))
    }
}

// ---------------------------------------------------------------------------
// Destructive pattern detection
// ---------------------------------------------------------------------------

/// Patterns that are considered destructive and warrant an extra warning.
///
/// This is not an exhaustive list — it covers the most dangerous common
/// patterns. The check is intentionally conservative (false positives are
/// acceptable; false negatives are not).
const DESTRUCTIVE_PATTERNS: &[&str] = &[
    "rm -rf",
    "rm -fr",
    "rm -r -f",
    "rm -f -r",
    "rmdir",
    "mkfs",
    "dd if=",
    "dd of=",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
    "init 0",
    "init 6",
    "> /dev/sd",
    "> /dev/nvme",
    "> /dev/hd",
    "> /dev/vd",
    ":(){:|:&};:",
    "chmod -R 777",
    "chmod 777",
    "chown -R",
    "iptables -F",
    "ip6tables -F",
    "systemctl stop",
    "systemctl disable",
    "kill -9",
    "killall",
    "pkill",
    "userdel",
    "usermod -L",
    "passwd -l",
    "umount",
    "mount -o remount",
];

/// Check whether a command matches any destructive pattern.
pub fn is_destructive(command: &str) -> bool {
    let lower = command.to_lowercase();
    DESTRUCTIVE_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Check whether a command writes to a system path (potential destruction).
///
/// Only checks the **immediate target** of each redirect operator (`>` or `>>`),
/// not system paths that appear elsewhere in the command. This prevents false
/// positives like `grep x > /tmp/a; cat /etc/passwd` where `/etc/passwd` is a
/// read target, not a write target.
fn writes_to_system_path(command: &str) -> bool {
    let lower = command.to_lowercase();
    // Remove non-redirect patterns that contain > (=>, ->, >=).
    let cleaned = lower.replace("=>", "").replace("->", "").replace(">=", "");

    let system_paths = ["/etc/", "/boot/", "/sys/", "/proc/", "/dev/", "/usr/", "/lib/"];

    // Split by shell operators to process each sub-command independently.
    for sub in cleaned.split([';', '|', '&']) {
        let sub = sub.trim();
        // Use char_indices() for byte-safe offsets — sub[...] slicing requires
        // byte positions, not character positions. Non-ASCII text before '>'
        // would otherwise cause a panic or incorrect extraction.
        let indices: Vec<(usize, char)> = sub.char_indices().collect();
        let mut i = 0;
        while i < indices.len() {
            if indices[i].1 == '>' {
                // Skip second '>' for '>>' append operator.
                let mut target_start = i + 1;
                if target_start < indices.len() && indices[target_start].1 == '>' {
                    target_start += 1;
                }
                // Skip whitespace after redirect operator.
                while target_start < indices.len() && indices[target_start].1.is_whitespace() {
                    target_start += 1;
                }
                // Extract the target token (up to next whitespace or end).
                let mut target_end = target_start;
                while target_end < indices.len() && !indices[target_end].1.is_whitespace() {
                    target_end += 1;
                }
                if target_end > target_start {
                    // Use byte offsets for slicing.
                    let byte_start = indices[target_start].0;
                    let byte_end = if target_end < indices.len() {
                        indices[target_end].0
                    } else {
                        sub.len()
                    };
                    let target = &sub[byte_start..byte_end];
                    // Strip surrounding shell quotes so that
                    // `echo foo >"/etc/passwd"` is still caught.
                    let target = target.trim_matches(|c| c == '"' || c == '\'');
                    // /dev/null is a null device, not a real system path write.
                    if target != "/dev/null" && system_paths.iter().any(|p| target.starts_with(p)) {
                        return true;
                    }
                }
                i = target_end;
            } else {
                i += 1;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Write/modify detection (denylist approach)
// ---------------------------------------------------------------------------

/// Patterns that indicate a command writes, modifies, or deletes something.
/// If ANY of these are present, the command requires confirmation.
const WRITE_PATTERNS: &[&str] = &[
    // Delete / remove
    "rm ", "rmdir ", "unlink ",
    // Copy / move / rename
    "cp ", "mv ", "install ",
    // Create
    "mkdir ", "touch ", "ln ",
    // Permissions
    "chmod ", "chown ", "chgrp ", "setfacl ",
    // Package management
    "apt ", "apt-get ", "yum ", "dnf ", "pip ", "pip3 ", "npm ", "yarn ",
    "cargo ", "go install", "gem ",
    // Service management — only write actions, not status/show/list
    "systemctl start", "systemctl stop", "systemctl restart",
    "systemctl reload", "systemctl enable", "systemctl disable",
    "systemctl mask", "systemctl unmask", "systemctl daemon-reload",
    // Disk / format
    "dd ", "mkfs", "fdisk ", "parted ",
    // Download to file
    "curl -o", "curl -O", "wget ",
    // In-place edit
    "sed -i", "perl -i",
    // Write to file
    "tee ",
    // Mount operations — only active mount, not listing
    "mount -t", "mount -o", "mount /",
    "umount ",
    // User management
    "useradd ", "userdel ", "usermod ", "passwd ", "groupadd ", "groupdel ",
    // Firewall
    "iptables ", "ip6tables ", "ufw ", "firewall-cmd",
    // Power
    "shutdown", "reboot", "halt", "poweroff", "init 0", "init 6",
    // Process kill
    "kill ", "killall", "pkill",
    // Network config — only changes, not reads
    "ip link set", "ip addr add", "ip addr del", "ip route add", "ip route del",
    "ip link set",
];

/// Basename of a path-like token (`/usr/bin/sudo` → `sudo`).
fn cmd_basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

/// Whether `flag` (possibly `--opt=value`) is one of `names` (e.g. `-u`, `--unset`).
fn flag_matches(flag: &str, names: &[&str]) -> bool {
    let head = flag.split('=').next().unwrap_or(flag);
    names.iter().any(|n| head == *n)
}

/// Skip leading wrapper flags; for flags that take a separate argument, skip
/// that argument too. Tokens with `=` already embed their value.
fn skip_wrapper_flags(words: &[&str], mut i: usize, flags_with_arg: &[&str]) -> usize {
    while i < words.len() && words[i].starts_with('-') {
        let flag = words[i];
        let embedded_value = flag.contains('=');
        let needs_arg = !embedded_value && flag_matches(flag, flags_with_arg);
        i += 1;
        if needs_arg && i < words.len() {
            i += 1;
        }
    }
    i
}

/// Privilege elevators that may prompt for a password and must never be
/// treated as read-only (Allowlist auto-approve). See #329.
///
/// Recognises bare names, path-qualified binaries (`/usr/bin/sudo`), and
/// common wrappers (`env`, `command`, `nice`, `nohup`, `time`, `timeout`, …)
/// so `env sudo ls` / `env -u FOO sudo ls` cannot sneak through Allowlist.
fn is_privilege_elevator(sub: &str) -> bool {
    // `env` flags that take a following argument (GNU / BSD common set).
    const ENV_FLAGS_WITH_ARG: &[&str] = &[
        "-u",
        "--unset",
        "-C",
        "--chdir",
        "-P",
        "-S",
        "--split-string",
    ];
    // `timeout` flags that take a following argument.
    const TIMEOUT_FLAGS_WITH_ARG: &[&str] =
        &["-k", "--kill-after", "-s", "--signal"];
    // `stdbuf` / `nice` / `ionice` value-taking short options (best-effort).
    const STDBUF_FLAGS_WITH_ARG: &[&str] = &["-i", "-o", "-e"];
    const NICE_FLAGS_WITH_ARG: &[&str] = &["-n", "--adjustment"];
    const IONICE_FLAGS_WITH_ARG: &[&str] = &["-c", "-n", "-p"];

    let words: Vec<&str> = sub.trim_start().split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let base = cmd_basename(words[i]);
        match base {
            "sudo" | "doas" | "su" => return true,
            "env" => {
                i += 1;
                i = skip_wrapper_flags(&words, i, ENV_FLAGS_WITH_ARG);
                // Skip KEY=VAL assignments.
                while i < words.len() {
                    let t = words[i];
                    if t.contains('=') && !t.starts_with('/') && !t.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "command" | "nohup" | "time" => {
                i += 1;
                // These wrappers' common flags do not take separate args.
                while i < words.len() && words[i].starts_with('-') {
                    i += 1;
                }
            }
            "nice" => {
                i += 1;
                i = skip_wrapper_flags(&words, i, NICE_FLAGS_WITH_ARG);
            }
            "ionice" => {
                i += 1;
                i = skip_wrapper_flags(&words, i, IONICE_FLAGS_WITH_ARG);
            }
            "timeout" => {
                i += 1;
                i = skip_wrapper_flags(&words, i, TIMEOUT_FLAGS_WITH_ARG);
                // Duration before the command.
                if i < words.len()
                    && words[i]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit())
                {
                    i += 1;
                }
            }
            "stdbuf" => {
                i += 1;
                i = skip_wrapper_flags(&words, i, STDBUF_FLAGS_WITH_ARG);
            }
            // First real command is not a privilege elevator.
            _ => return false,
        }
    }
    false
}

/// Detect `sysctl` forms that **write** a kernel parameter.
///
/// Read examples (not write): `sysctl hw.memsize`, `sysctl -n hw.ncpu`, `sysctl -a`.
/// Write examples: `sysctl -w key=value`, `sysctl key=value`.
fn is_sysctl_write(sub: &str) -> bool {
    let s = sub.trim_start();
    if s != "sysctl" && !s.starts_with("sysctl ") {
        return false;
    }
    let rest = s.strip_prefix("sysctl").unwrap_or("").trim_start();
    for token in rest.split_whitespace() {
        if token == "-w" || token.starts_with("-w") {
            return true;
        }
        if token.starts_with('-') {
            continue;
        }
        // First non-flag argument: `key=value` is a write; bare `key` is a read.
        return token.contains('=');
    }
    false
}

/// Check whether a command modifies the system (writes, deletes, installs, etc.).
pub fn is_write_command(command: &str) -> bool {
    let lower = command.to_lowercase();

    // Check for redirect operators (> or >>), but ignore harmless redirects
    // to /dev/null and stderr/stdout duplication (2>&1, 1>&2).
    let redirect_cleaned = lower
        .replace("2>/dev/null", "")
        .replace("1>/dev/null", "")
        .replace(">/dev/null", "")
        .replace("&>/dev/null", "")
        .replace("2>&1", "")
        .replace("1>&2", "");
    // Remove non-redirect patterns that contain > (=>, ->, >=).
    let cleaned = redirect_cleaned.replace("=>", "").replace("->", "").replace(">=", "");
    if cleaned.contains('>') {
        return true;
    }

    // Split command by shell operators to check each sub-command.
    // This prevents false positives like "at " matching "cat ".
    let sub_commands = lower
        .split([';', '|', '&'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    for sub in sub_commands {
        // Any sudo/doas/su segment needs confirmation — never Allowlist auto-approve (#329).
        if is_privilege_elevator(sub) {
            return true;
        }

        if is_sysctl_write(sub) {
            return true;
        }

        for pattern in WRITE_PATTERNS {
            // Match if the sub-command starts with the pattern.
            if sub.starts_with(pattern) || sub == pattern.trim() {
                return true;
            }
        }
    }

    false
}

/// Check whether a command starts with a known read-only command.
pub fn is_readonly(command: &str) -> bool {
    !is_write_command(command)
}

// ---------------------------------------------------------------------------
// Confirmation decision logic
// ---------------------------------------------------------------------------

/// The result of a confirmation check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmDecision {
    /// The command can be executed without asking the user.
    AutoApproved,
    /// The user must be asked for confirmation.
    NeedsConfirmation,
    /// The command is blocked (too dangerous).
    Blocked(String),
}

/// Decide what to do with a command based on the confirm mode and security checks.
///
/// - `Never` → always auto-approve (dangerous).
/// - `Allowlist` → auto-approve read-only commands, confirm everything else.
/// - `Always` → confirm everything.
/// - `Explain` → confirm everything (same as `Always`), plus the agent
///   requires a mandatory `explanation` field on every tool call.
///
/// Destructive commands always require confirmation (even in `Never` mode they
/// get a warning, but are still auto-approved — the user chose `Never`).
pub fn check_command(command: &str, mode: CommandConfirmMode) -> ConfirmDecision {
    let destructive = is_destructive(command) || writes_to_system_path(command);

    match mode {
        CommandConfirmMode::Never => {
            if destructive {
                // Still auto-approve, but the confirmer can log a warning.
                ConfirmDecision::AutoApproved
            } else {
                ConfirmDecision::AutoApproved
            }
        }
        CommandConfirmMode::Allowlist => {
            if is_readonly(command) && !destructive {
                ConfirmDecision::AutoApproved
            } else {
                ConfirmDecision::NeedsConfirmation
            }
        }
        CommandConfirmMode::Always | CommandConfirmMode::Explain => {
            ConfirmDecision::NeedsConfirmation
        }
    }
}

/// Determine if a tool kind requires confirmation given the confirm mode.
pub fn tool_needs_confirmation(kind: ToolKind, command: &str, mode: CommandConfirmMode) -> ConfirmDecision {
    match kind {
        ToolKind::RunCommand | ToolKind::StartBackgroundJob => check_command(command, mode),
        ToolKind::BackgroundJobStatus | ToolKind::ListBackgroundJobs => {
            match mode {
                CommandConfirmMode::Never => ConfirmDecision::AutoApproved,
                CommandConfirmMode::Allowlist => ConfirmDecision::AutoApproved,
                CommandConfirmMode::Always | CommandConfirmMode::Explain => {
                    ConfirmDecision::NeedsConfirmation
                }
            }
        }
        ToolKind::CancelBackgroundJob => check_command("kill ", mode),
        // read_file and list_dir are wrappers around cat/ls — check the
        // generated command, but they're typically read-only.
        ToolKind::ReadFile | ToolKind::ListDir => {
            if is_readonly(command) {
                match mode {
                    CommandConfirmMode::Never => ConfirmDecision::AutoApproved,
                    CommandConfirmMode::Allowlist => ConfirmDecision::AutoApproved,
                    CommandConfirmMode::Always | CommandConfirmMode::Explain => {
                        ConfirmDecision::NeedsConfirmation
                    }
                }
            } else {
                check_command(command, mode)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CliConfirmer — simple stdin-based confirmer
// ---------------------------------------------------------------------------

/// A simple command-line confirmer that reads y/n from stdin.
pub struct CliConfirmer;

impl CliConfirmer {
    pub fn new() -> Self {
        Self
    }
}

impl Default for CliConfirmer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl CommandConfirmer for CliConfirmer {
    async fn confirm(&self, command: &str, explanation: &str, destructive: bool) -> Result<bool> {
        // Use blocking stdin in a spawn_blocking to avoid blocking the async runtime.
        let command = command.to_string();
        let explanation = explanation.to_string();
        tokio::task::spawn_blocking(move || {
            use std::io::{self, BufRead, Write};

            let mut stdout = io::stdout();
            let stdin = io::stdin();

            writeln!(stdout, "\n┌─ Command proposed by agent:").ok();
            if !explanation.is_empty() {
                writeln!(stdout, "│ Explanation: {explanation}").ok();
            }
            if destructive {
                writeln!(stdout, "│ ⚠ WARNING: This command may be destructive!").ok();
            }
            writeln!(stdout, "│ Command: {command}").ok();
            write!(stdout, "└─ Approve? [y/N] ").ok();
            stdout.flush().ok();

            let mut input = String::new();
            stdin.lock().read_line(&mut input).ok();

            let approved = input.trim().eq_ignore_ascii_case("y")
                || input.trim().eq_ignore_ascii_case("yes");

            if approved {
                writeln!(stdout, "  → Approved").ok();
            } else {
                writeln!(stdout, "  → Denied").ok();
            }

            Ok(approved)
        })
        .await
        .map_err(|e| filar_core::CoreError::Other(format!("confirmer task failed: {e}")))?
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_destructive_rm_rf() {
        assert!(is_destructive("rm -rf /"));
        assert!(is_destructive("sudo rm -rf /tmp/*"));
        assert!(is_destructive("RM -RF /home"));
    }

    #[test]
    fn detect_destructive_mkfs() {
        assert!(is_destructive("mkfs.ext4 /dev/sda1"));
    }

    #[test]
    fn detect_destructive_dd() {
        assert!(is_destructive("dd if=/dev/zero of=/dev/sda"));
    }

    #[test]
    fn not_destructive_ls() {
        assert!(!is_destructive("ls -la /tmp"));
        assert!(!is_destructive("cat /etc/hostname"));
        assert!(!is_destructive("echo hello"));
    }

    #[test]
    fn detect_system_redirect() {
        assert!(writes_to_system_path("echo foo > /etc/passwd"));
        assert!(writes_to_system_path("echo bar >> /boot/grub.cfg"));
        assert!(!writes_to_system_path("echo foo > /tmp/test"));
        // /dev/null is a null device, not a real system path write.
        assert!(!writes_to_system_path("echo foo > /dev/null"));
        assert!(!writes_to_system_path("echo foo 2>/dev/null"));
        // System path in a *read* sub-command must not trigger.
        assert!(!writes_to_system_path("grep x > /tmp/a; cat /etc/passwd"));
        // /dev/sda is a real device — should be flagged.
        assert!(writes_to_system_path("dd if=/dev/zero > /dev/sda"));
        // Append to system path.
        assert!(writes_to_system_path("echo bad >> /etc/passwd"));
        // Quoted redirect targets must still be caught.
        assert!(writes_to_system_path("echo foo >\"/etc/passwd\""));
        assert!(writes_to_system_path("echo foo >>'/etc/passwd'"));
        // Non-ASCII before '>' must not panic (byte-safe indexing).
        assert!(writes_to_system_path("echo привет > /etc/passwd"));
        assert!(!writes_to_system_path("echo привет > /tmp/test"));
    }

    #[test]
    fn readonly_commands() {
        assert!(is_readonly("ls -la /tmp"));
        assert!(is_readonly("cat /etc/hostname"));
        assert!(is_readonly("ps aux"));
        assert!(is_readonly("grep foo bar.txt"));
        assert!(is_readonly("pwd"));
        assert!(is_readonly("echo hello"));
        assert!(is_readonly("hostname"));
        assert!(is_readonly("ip -4 addr show | grep inet | awk '{print $2}'"));
        // Redirects to /dev/null are read-only
        assert!(is_readonly("cat /etc/os-release 2>/dev/null || cat /etc/redhat-release 2>/dev/null || echo unknown OS"));
        assert!(is_readonly("ls -la /tmp 2>/dev/null"));
        assert!(is_readonly("find / -name foo 2>/dev/null"));
    }

    #[test]
    fn not_readonly_commands() {
        assert!(!is_readonly("rm /tmp/file"));
        assert!(!is_readonly("chmod 755 /tmp"));
        assert!(!is_readonly("curl -o file http://example.com"));
        assert!(!is_readonly("echo foo > /tmp/test"));
        assert!(!is_readonly("mkdir /tmp/newdir"));
        assert!(!is_readonly("systemctl restart nginx"));
        assert!(!is_readonly("apt install htop"));
    }

    #[test]
    fn sudo_and_privilege_elevators_are_never_readonly() {
        assert!(!is_readonly("sudo sysctl iogpu.wired_limit_mb=114688 2>&1"));
        assert!(!is_readonly("sudo ls /root"));
        assert!(!is_readonly("sudo -n true"));
        assert!(!is_readonly("doas pkg install foo"));
        assert!(!is_readonly("su -"));
        assert!(!is_readonly("su root -c id"));
        // Wrappers / path-qualified forms must not bypass Allowlist (#329 review).
        assert!(!is_readonly("env sudo ls /root"));
        assert!(!is_readonly("env FOO=1 sudo -n true"));
        assert!(!is_readonly("command sudo ls /root"));
        assert!(!is_readonly("/usr/bin/sudo ls /root"));
        assert!(!is_readonly("/usr/bin/env sudo id"));
        assert!(!is_readonly("nice sudo ls"));
        assert!(!is_readonly("nohup sudo ls"));
        assert!(!is_readonly("timeout 5 sudo ls"));
        // Flags that take an argument must not eat the elevator (#330 review).
        assert!(!is_readonly("env -u FOO sudo ls /root"));
        assert!(!is_readonly("env --unset FOO sudo id"));
        assert!(!is_readonly("env -i -u PATH sudo -n true"));
        // Boolean / unknown wrapper flags are still skipped by skip_wrapper_flags
        // (anything starting with '-'), so these must keep detecting sudo.
        assert!(!is_readonly("env -i sudo ls"));
        assert!(!is_readonly("nice -v sudo ls"));
        assert!(!is_readonly("timeout -v 5 sudo ls"));
        assert!(!is_readonly("stdbuf -oL sudo ls"));
        assert!(!is_readonly("timeout -k 5s 10s sudo ls"));
        assert!(!is_readonly("timeout --kill-after=5s 10 sudo id"));
        assert!(!is_readonly("nice -n 10 sudo ls"));
        // `sort` / bare mention of the word is not an elevator.
        assert!(is_readonly("sort /tmp/a"));
        assert!(is_readonly("echo sudo"));
        assert_eq!(
            check_command(
                "sudo sysctl iogpu.wired_limit_mb=114688 2>&1",
                CommandConfirmMode::Allowlist
            ),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("sudo ls /tmp", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("env sudo ls /root", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("/usr/bin/sudo id", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("env -u FOO sudo ls", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("env -i sudo ls", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("timeout -k 5s 10s sudo ls", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("timeout -v 5 sudo ls", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
    }

    #[test]
    fn sysctl_write_vs_read() {
        // Writes
        assert!(!is_readonly("sysctl iogpu.wired_limit_mb=114688"));
        assert!(!is_readonly("sysctl -w kern.maxfiles=65536"));
        assert_eq!(
            check_command(
                "sysctl iogpu.wired_limit_mb=114688",
                CommandConfirmMode::Allowlist
            ),
            ConfirmDecision::NeedsConfirmation
        );
        // Reads stay allowlisted
        assert!(is_readonly("sysctl hw.memsize"));
        assert!(is_readonly("sysctl -n hw.ncpu"));
        assert!(is_readonly("sysctl -a"));
        assert_eq!(
            check_command("sysctl -n hw.memsize", CommandConfirmMode::Allowlist),
            ConfirmDecision::AutoApproved
        );
    }

    #[test]
    fn check_always_mode() {
        assert_eq!(
            check_command("ls", CommandConfirmMode::Always),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("rm -rf /", CommandConfirmMode::Always),
            ConfirmDecision::NeedsConfirmation
        );
    }

    #[test]
    fn check_never_mode() {
        assert_eq!(
            check_command("ls", CommandConfirmMode::Never),
            ConfirmDecision::AutoApproved
        );
        assert_eq!(
            check_command("rm -rf /", CommandConfirmMode::Never),
            ConfirmDecision::AutoApproved
        );
    }

    #[test]
    fn check_allowlist_mode() {
        // Read-only → auto-approved
        assert_eq!(
            check_command("ls -la", CommandConfirmMode::Allowlist),
            ConfirmDecision::AutoApproved
        );
        assert_eq!(
            check_command("cat /etc/hostname", CommandConfirmMode::Allowlist),
            ConfirmDecision::AutoApproved
        );
        // Write command → needs confirmation
        assert_eq!(
            check_command("curl -o file http://example.com", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
        // Destructive → needs confirmation
        assert_eq!(
            check_command("rm -rf /tmp", CommandConfirmMode::Allowlist),
            ConfirmDecision::NeedsConfirmation
        );
    }

    #[test]
    fn tool_needs_confirmation_read_file() {
        // read_file generates "cat <path>" — read-only
        let decision = tool_needs_confirmation(
            ToolKind::ReadFile,
            "cat /etc/hostname",
            CommandConfirmMode::Allowlist,
        );
        assert_eq!(decision, ConfirmDecision::AutoApproved);

        // In Always mode, still needs confirmation
        let decision = tool_needs_confirmation(
            ToolKind::ReadFile,
            "cat /etc/hostname",
            CommandConfirmMode::Always,
        );
        assert_eq!(decision, ConfirmDecision::NeedsConfirmation);
    }

    #[test]
    fn check_explain_mode() {
        // Read-only commands also need confirmation in Explain mode.
        assert_eq!(
            check_command("ls", CommandConfirmMode::Explain),
            ConfirmDecision::NeedsConfirmation
        );
        assert_eq!(
            check_command("cat /etc/hostname", CommandConfirmMode::Explain),
            ConfirmDecision::NeedsConfirmation
        );
        // Destructive commands also need confirmation.
        assert_eq!(
            check_command("rm -rf /", CommandConfirmMode::Explain),
            ConfirmDecision::NeedsConfirmation
        );
    }

    #[test]
    fn tool_needs_confirmation_explain_read_file() {
        // read_file generates "cat <path>" — read-only, but Explain requires confirmation.
        let decision = tool_needs_confirmation(
            ToolKind::ReadFile,
            "cat /etc/hostname",
            CommandConfirmMode::Explain,
        );
        assert_eq!(decision, ConfirmDecision::NeedsConfirmation);
    }

    #[test]
    fn tool_needs_confirmation_explain_list_dir() {
        // list_dir generates "ls -la <path>" — read-only, but Explain requires confirmation.
        let decision = tool_needs_confirmation(
            ToolKind::ListDir,
            "ls -la /var/log",
            CommandConfirmMode::Explain,
        );
        assert_eq!(decision, ConfirmDecision::NeedsConfirmation);
    }
}
