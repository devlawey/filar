//! Asking a host which OS family it belongs to, once (#425).
//!
//! The parsing lives in [`filar_core::os_family`]; this module is the part
//! that needs a host and a runtime: run [`OS_RELEASE_COMMAND`] over the
//! executor, keep the answer, and never ask again.
//!
//! # Why the caching is the point
//!
//! A fleet operation resolves a command variant per check per host. Asking
//! the host its family each time would put a round trip in front of every
//! check — on a group of twelve hosts running eight checks, ninety-six
//! extra commands to learn the same fact. The answer also cannot change
//! under us within a session: a host does not become Alpine halfway
//! through.
//!
//! # Which executor to pass
//!
//! Pass the host's own executor — the same one its session runs commands
//! through. For a fleet host that is the `ReadOnlyExecutor`-wrapped one
//! (#419), so the probe inherits exactly the transport gating that host
//! already has. [`OS_RELEASE_COMMAND`] is a `const` in `filar-core`, never
//! model-supplied and never assembled from input, and it is inside the
//! compiled-in read-only allowlist —
//! `crates/transport/tests/fleet_catalog_readonly.rs` asserts that, and
//! the tests below assert the probe issues that constant and nothing else.
//!
//! # Open question: the confirmation gate (#425 review, unresolved)
//!
//! **Nothing calls [`detect`][OsFamilyProbe::detect] yet**, so no command
//! reaches a host today. The fleet operation layer (#426) landed as pure
//! model and asks nobody anything, and the fan-out over a group (#427)
//! takes the command it runs as an **input** — resolving a check's per-OS
//! variant is its caller's job — so neither wired a probe up. Before one
//! is, a question has to be settled by the project owners, not here:
//!
//! Does AGENTS.md invariant 2 ("in confirm mode no command runs on the
//! remote machine without explicit user approval; do not weaken this gate
//! and do not add bypasses") cover an automatic probe like this one?
//!
//! The gate as built is not an executor wrapper: it lives in the agent
//! loop, gating the command the model proposed. Other transport
//! bookkeeping — the OSC 7 cwd sync, whose `set_cwd` contract calls itself
//! "not an LLM tool call" — already runs unprompted on the same channel.
//! But an existing pattern is not a licence to extend it, and the
//! invariant is written without an exception for read-only or
//! infrastructure commands. This module therefore does **not** claim an
//! exception: whether the first probe per host needs a user gate is open,
//! and it must be answered by whoever first calls `detect` — the code that
//! decides to probe, which on the fleet side is the confirmation gate in
//! the UI (#435: "one approval for a read-only operation"), not a library
//! underneath it.
//!
//! # A failure to reach the host is not an answer
//!
//! Two failures look alike and must not be treated alike. A command that
//! *ran* and produced nothing placeable — no `/etc/os-release`, an exotic
//! distribution — is a real answer of [`OsFamily::Unknown`], and it is
//! cached: asking again would produce the same nothing. A command that
//! never *completed* — the connection dropped, or it was killed and
//! `CommandResult::exit_code` is `None` — is not an answer at all: it is
//! reported as an error and **not** cached, so a later call can try again.
//! Caching one of those would quietly mark every check on the host "not
//! applicable" for the rest of the session.

use tokio::sync::OnceCell;

use filar_core::{CoreError, OsFamily, Result, OS_RELEASE_COMMAND};
use filar_transport::CommandExecutor;

/// Detects and remembers one host's OS family.
///
/// Hold one per host, for as long as the session to that host lasts.
#[derive(Debug, Default)]
pub struct OsFamilyProbe {
    cached: OnceCell<OsFamily>,
}

impl OsFamilyProbe {
    /// A probe that has not asked yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// A probe that already knows the answer.
    ///
    /// For restoring a saved fleet session (#442) without re-probing every
    /// host, and for tests.
    pub fn with_known(family: OsFamily) -> Self {
        let cached = OnceCell::new();
        // The cell is fresh, so this cannot be already-initialised.
        let _ = cached.set(family);
        Self { cached }
    }

    /// A probe for a target whose transport is WinRM/PowerShell (#710).
    ///
    /// The transport already says the host is Windows, so no command is
    /// sent: `/etc/os-release` does not exist there, and an automatic
    /// probe would raise the confirmation-gate question from the module
    /// docs for no gain. [`detect`](Self::detect) returns
    /// [`OsFamily::Windows`] without touching the executor.
    pub fn for_windows_transport() -> Self {
        Self::with_known(OsFamily::Windows)
    }

    /// The family, asking the host only the first time.
    ///
    /// Concurrent callers share one probe: `OnceCell` runs the initialiser
    /// once and the rest await its result, so a burst of checks starting
    /// together still costs one command.
    ///
    /// `exec` must be the host's own executor, so the probe runs under
    /// whatever gating that host already has — see the module docs,
    /// including the open question about the confirmation gate.
    ///
    /// Returns `Err` only when the command could not be run at all — see
    /// the module docs on why that case is not cached.
    pub async fn detect(&self, exec: &dyn CommandExecutor) -> Result<OsFamily> {
        self.cached
            .get_or_try_init(|| async {
                let result = exec.run(OS_RELEASE_COMMAND).await?;
                match result.exit_code {
                    Some(0) => {}
                    // The command ran and the host has no readable
                    // os-release. That is an answer: Unknown, and it sticks.
                    Some(code) => {
                        tracing::debug!(
                            exit_code = code,
                            "os-release unreadable; treating the OS family as unknown"
                        );
                        return Ok(OsFamily::Unknown);
                    }
                    // `None` means killed or exited abnormally — per the
                    // `CommandResult` contract, the command did not complete.
                    // That is the "not an answer" case from the module docs,
                    // so it must not be cached: a signal-terminated probe
                    // would otherwise mark the host Unknown for the whole
                    // session.
                    None => {
                        return Err(CoreError::Other(format!(
                            "OS detection command did not complete on the host \
                             (killed or abnormal exit): {OS_RELEASE_COMMAND}"
                        )))
                    }
                }
                let family = OsFamily::from_os_release(&result.stdout);
                tracing::debug!(%family, "detected OS family");
                Ok(family)
            })
            .await
            .copied()
    }

    /// The remembered family, without asking.
    ///
    /// `None` means no successful probe has happened yet.
    pub fn cached(&self) -> Option<OsFamily> {
        self.cached.get().copied()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use filar_core::CoreError;
    use filar_transport::{CommandResult, StreamEvent};
    use tokio::sync::mpsc;

    use super::*;

    /// What the fake host should do when asked.
    #[derive(Clone)]
    enum Behaviour {
        /// The command ran and printed this, exiting 0.
        Prints(&'static str),
        /// The command ran and failed (no such file).
        Fails,
        /// The command was killed — no exit code at all.
        Killed,
        /// The command never ran — the connection is gone.
        Unreachable,
    }

    struct FakeHost {
        behaviour: std::sync::Mutex<Behaviour>,
        calls: AtomicUsize,
    }

    impl FakeHost {
        fn new(behaviour: Behaviour) -> Arc<Self> {
            Arc::new(Self {
                behaviour: std::sync::Mutex::new(behaviour),
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn set(&self, behaviour: Behaviour) {
            *self.behaviour.lock().expect("test mutex") = behaviour;
        }
    }

    #[filar_transport::async_trait]
    impl CommandExecutor for FakeHost {
        async fn run(&self, command: &str) -> Result<CommandResult> {
            assert_eq!(
                command, OS_RELEASE_COMMAND,
                "the probe must run the pinned detection command"
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            let behaviour = self.behaviour.lock().expect("test mutex").clone();
            match behaviour {
                Behaviour::Prints(stdout) => Ok(CommandResult {
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: Duration::from_millis(0),
                    cwd: None,
                }),
                Behaviour::Fails => Ok(CommandResult {
                    stdout: String::new(),
                    stderr: "cat: /etc/os-release: No such file or directory".into(),
                    exit_code: Some(1),
                    duration: Duration::from_millis(0),
                    cwd: None,
                }),
                Behaviour::Killed => Ok(CommandResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: None,
                    duration: Duration::from_millis(0),
                    cwd: None,
                }),
                Behaviour::Unreachable => {
                    Err(CoreError::ConnectionLost("channel closed".into()))
                }
            }
        }

        async fn run_streaming(&self, _command: &str) -> Result<mpsc::Receiver<StreamEvent>> {
            unreachable!("the probe does not stream")
        }

        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    const ALPINE: &str = "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.20.3\n";
    const ALMA: &str = "NAME=\"AlmaLinux\"\nID=\"almalinux\"\nID_LIKE=\"rhel centos fedora\"\n";

    #[tokio::test]
    async fn the_family_is_detected_from_the_host() {
        let host = FakeHost::new(Behaviour::Prints(ALPINE));
        let probe = OsFamilyProbe::new();
        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Alpine);

        let host = FakeHost::new(Behaviour::Prints(ALMA));
        let probe = OsFamilyProbe::new();
        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Rhel);
    }

    /// The reason this type exists: one command per session, not per check.
    #[tokio::test]
    async fn the_host_is_asked_only_once() {
        let host = FakeHost::new(Behaviour::Prints(ALPINE));
        let probe = OsFamilyProbe::new();

        for _ in 0..8 {
            assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Alpine);
        }
        assert_eq!(host.calls(), 1, "the probe must cache the first answer");
        assert_eq!(probe.cached(), Some(OsFamily::Alpine));
    }

    /// Checks start together, so the burst case is the normal case.
    #[tokio::test]
    async fn concurrent_callers_share_one_probe() {
        let host = FakeHost::new(Behaviour::Prints(ALPINE));
        let probe = Arc::new(OsFamilyProbe::new());

        let mut tasks = Vec::new();
        for _ in 0..16 {
            let probe = probe.clone();
            let host = host.clone();
            tasks.push(tokio::spawn(async move {
                probe.detect(host.as_ref()).await.unwrap()
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), OsFamily::Alpine);
        }
        assert_eq!(host.calls(), 1);
    }

    /// A command that ran and found nothing is a real answer, so it sticks.
    #[tokio::test]
    async fn a_host_without_os_release_is_unknown_and_cached() {
        let host = FakeHost::new(Behaviour::Fails);
        let probe = OsFamilyProbe::new();

        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Unknown);
        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Unknown);
        assert_eq!(host.calls(), 1, "a real answer is not re-asked");
        assert_eq!(probe.cached(), Some(OsFamily::Unknown));
    }

    /// `exit_code: None` means killed or abnormal, per the `CommandResult`
    /// contract — the command did not complete, so it is not an answer and
    /// must not stick. Found in review: the first cut cached it as
    /// `Unknown`, contradicting this module's own docs.
    #[tokio::test]
    async fn an_abnormally_terminated_probe_is_an_error_and_is_not_cached() {
        let host = FakeHost::new(Behaviour::Killed);
        let probe = OsFamilyProbe::new();

        assert!(probe.detect(host.as_ref()).await.is_err());
        assert_eq!(probe.cached(), None, "a killed probe must not be cached");

        host.set(Behaviour::Prints(ALPINE));
        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Alpine);
        assert_eq!(host.calls(), 2, "the retry happened because nothing was cached");
    }

    /// A command that never ran is not an answer: caching it would mark
    /// every variant-carrying check "not applicable" for the whole session.
    #[tokio::test]
    async fn an_unreachable_host_is_an_error_and_is_not_cached() {
        let host = FakeHost::new(Behaviour::Unreachable);
        let probe = OsFamilyProbe::new();

        assert!(probe.detect(host.as_ref()).await.is_err());
        assert_eq!(probe.cached(), None, "a failed probe must not be cached");

        // The host comes back; the next call gets the real answer.
        host.set(Behaviour::Prints(ALMA));
        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Rhel);
        assert_eq!(probe.cached(), Some(OsFamily::Rhel));
        assert_eq!(host.calls(), 2, "the retry is the second call, and the last");

        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Rhel);
        assert_eq!(host.calls(), 2);
    }

    #[tokio::test]
    async fn a_known_family_is_never_probed() {
        let host = FakeHost::new(Behaviour::Unreachable);
        let probe = OsFamilyProbe::with_known(OsFamily::Debian);

        assert_eq!(probe.cached(), Some(OsFamily::Debian));
        assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Debian);
        assert_eq!(host.calls(), 0);
    }

    /// #710: a WinRM target is Windows by transport; even a host that would
    /// answer `cat /etc/os-release` (or fail it) is never asked.
    #[tokio::test]
    async fn a_windows_transport_is_known_without_a_command() {
        for behaviour in [
            Behaviour::Unreachable,
            Behaviour::Prints("ID=debian\n"),
        ] {
            let host = FakeHost::new(behaviour);
            let probe = OsFamilyProbe::for_windows_transport();
            assert_eq!(probe.cached(), Some(OsFamily::Windows));
            assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Windows);
            assert_eq!(probe.detect(host.as_ref()).await.unwrap(), OsFamily::Windows);
            assert_eq!(host.calls(), 0);
        }
    }

    /// The executor a fleet host actually gets is wrapped in
    /// `ReadOnlyExecutor`, so the probe has to work through it. It does,
    /// because its command is in the allowlist — not because anything
    /// exempts it. This pins allowlist compatibility only; it says nothing
    /// about the confirmation gate, which is the open question in the
    /// module docs.
    #[tokio::test]
    async fn the_probe_works_through_the_read_only_gate() {
        let host = FakeHost::new(Behaviour::Prints(ALPINE));
        let gated = filar_transport::ReadOnlyExecutor::new(host.clone());
        let probe = OsFamilyProbe::new();

        assert_eq!(probe.detect(&gated).await.unwrap(), OsFamily::Alpine);
        assert_eq!(host.calls(), 1, "the gate forwarded the probe");
    }

    /// The probe and the catalog have to agree end to end: detect, then
    /// resolve the built-in check that actually varies.
    #[tokio::test]
    async fn detection_feeds_the_catalog_variant_choice() {
        use filar_core::{CommandForOs, FleetCheckCatalog};

        let catalog = FleetCheckCatalog::builtin();
        let disk = catalog.get("disk-usage").expect("built-in check missing");

        let alpine = FakeHost::new(Behaviour::Prints(ALPINE));
        let probe = OsFamilyProbe::new();
        let family = probe.detect(alpine.as_ref()).await.unwrap();
        assert_eq!(disk.command_for(family), CommandForOs::Runnable("df"));

        let alma = FakeHost::new(Behaviour::Prints(ALMA));
        let probe = OsFamilyProbe::new();
        let family = probe.detect(alma.as_ref()).await.unwrap();
        assert_eq!(
            disk.command_for(family),
            CommandForOs::Runnable("df --output=source,size,used,avail,pcent,target")
        );
    }
}
