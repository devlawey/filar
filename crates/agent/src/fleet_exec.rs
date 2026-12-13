//! A [`CommandExecutor`] for a whole fleet (#435).
//!
//! The fleet agent works over the same trait as any other agent — one
//! `run(command)` — so nothing about SSH or about groups leaks into the
//! agent loop (AGENTS.md, invariant 4). Behind that one call this executor
//! does what the fleet layer already knows how to do:
//!
//! 1. refuses anything the read-only allowlist rejects, before any host is
//!    contacted (the per-host `ReadOnlyExecutor` refuses it again — two
//!    independent layers, #419);
//! 2. opens a fresh operation over the composition frozen when the fleet
//!    was entered ([`FleetOperation::reopen`], #426) — never re-resolving
//!    the group's tags;
//! 3. fans the command out under the group's `max_parallel` and per-host
//!    deadline ([`run_on_fleet`], #427);
//! 4. classifies every host, silent ones included ([`OperationResult`],
//!    #428), and folds the answers into one difference table ([`fold`],
//!    #430).
//!
//! What comes back is the summary headline and the fold — **never host
//! output**. The fold of an ad-hoc command compares whole outputs by
//! digest ([`FleetCheck::ad_hoc`]), so the model learns who agrees with
//! whom and nothing a host printed (#430's containment argument).
//!
//! # Connections
//!
//! A host is connected on first use and the connection is kept for the
//! next command. How to connect is the caller's [`HostConnector`] — this
//! crate does not open SSH sessions itself, and the connector is where the
//! read-only wrapper goes on. A host that cannot be reached comes out as
//! "no contact" in the summary and is tried again on the next command; the
//! failure is not cached. A cached connection that is lost mid-command is
//! dropped the same way, so the next command reconnects instead of reusing
//! a dead session.
//!
//! # Credentials
//!
//! Each host connects with its own credentials, resolved when the fleet
//! opened ([`FleetCredentials`], #436). A host without them has no task:
//! it is never contacted, the summary marks it skipped, and the radius
//! does not name it. The connector is handed the host's own target and
//! nothing else, so one host's secret cannot reach another.
//!
//! # Cancellation
//!
//! [`cancel`](CommandExecutor::cancel) during a `run` cancels **the
//! operation** (#437): no queued host is started, every running host gets a
//! Ctrl-C and is drained ([`run_on_fleet_until`]), and the `run` still
//! returns — with the summary and fold of whatever answered before the
//! cancellation, and the rest marked `cancelled`. A caller that wants the
//! partial result keeps awaiting `run` after calling `cancel` instead of
//! dropping it. With no `run` in flight (one that was dropped, say) it
//! falls back to forwarding Ctrl-C to every connected host.
//!
//! # What the person sees
//!
//! Besides the fold for the model, every operation — a cancelled one too —
//! is turned into a [`FleetView`]: groups with a sample of what the hosts
//! answered, and the hosts without a value (#438). It goes to the observer
//! set with [`FleetExecutor::with_observer`], i.e. to the UI only. That
//! path carries host output; nothing on it reaches the tool result.
//!
//! # Canary writes (#703)
//!
//! [`run`](CommandExecutor::run) stays read-only. A staged write of a
//! canary group goes through [`FleetExecutor::run_canary`] and
//! [`FleetExecutor::run_rest`] (or [`FleetExecutor::run_write_plan`]),
//! which need a separate, unwrapped connector set with
//! [`FleetExecutor::with_write_connector`] — refused for any group that is
//! not a canary group. Each stage runs only after its own confirmation.

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::{self, StreamExt};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use filar_core::config::SshTarget;
use filar_core::error::{CoreError, Result};
use filar_core::fleet_checks::FleetCheck;
use filar_core::fleet_op::{FleetOperation, FleetTarget, OperationId};
use filar_transport::ReadOnlyCatalog;
use filar_transport::{is_connection_lost, CommandExecutor, CommandResult};

use crate::fleet_creds::FleetCredentials;
use crate::fleet_file_fold::{fold_file, Expected};
use crate::fleet_fold::fold;
use crate::fleet_result::{NotAsked, OperationResult};
use crate::fleet_run::{run_on_fleet_observed, HostRun, HostTask};
use crate::fleet_view::{FleetStatus, FleetView};
use crate::preprocess::PreprocessorRegistry;

mod canary;
pub use canary::WriteRun;

/// Opens a connection to one fleet host.
///
/// The executor it returns is used as is, so it must already carry the
/// read-only wrapper (`filar_transport::readonly::ReadOnlyExecutor`).
pub type HostConnector =
    Arc<dyn Fn(FleetTarget) -> BoxFuture<'static, Result<Arc<dyn CommandExecutor>>> + Send + Sync>;

/// One `run` = one read-only question to every host of a fleet.
pub struct FleetExecutor {
    /// Id of the operation this executor was built from — the one whose
    /// composition the UI shows as the radius.
    source: OperationId,
    /// The composition frozen when the fleet was entered.
    fleet: FleetOperation,
    /// Who takes part and with which target, resolved at fleet entry.
    credentials: FleetCredentials,
    connect: HostConnector,
    /// Live connections by member index. Held only to read or fill slots,
    /// never across a command, so [`cancel`](CommandExecutor::cancel) is
    /// never blocked by a running fan-out.
    hosts: Mutex<Vec<Option<Arc<dyn CommandExecutor>>>>,
    /// The cancellation of the `run` in flight, tagged with its number so a
    /// finished run clears only its own entry. A plain `std` mutex: it is
    /// never held across an `.await`.
    current: std::sync::Mutex<Option<(u64, CancellationToken)>>,
    /// Numbers the runs for `current`.
    runs: std::sync::atomic::AtomicU64,
    /// Receives the person-facing view of every operation (#438).
    observer: Option<FleetObserver>,
    /// Receives the answering count as an operation progresses (#439).
    status: Option<FleetStatusObserver>,
    /// Connects a host for a canary write (#703): no read-only wrapper.
    /// Set only for a canary group; `None` = no write is possible.
    write_connect: Option<HostConnector>,
}

/// Receives the [`FleetStatus`] of an operation: at its start, after every
/// host that answers, and at its end (#439).
pub type FleetStatusObserver = Arc<dyn Fn(FleetStatus) + Send + Sync>;

/// Receives the [`FleetView`] of every operation — for the UI, never the
/// model.
pub type FleetObserver = Arc<dyn Fn(FleetView) + Send + Sync>;

/// Clears [`FleetExecutor::current`] when its `run` ends — returned or
/// dropped — so a later `cancel` does not fire a token nobody watches.
struct CurrentRun<'a> {
    slot: &'a std::sync::Mutex<Option<(u64, CancellationToken)>>,
    id: u64,
}

impl Drop for CurrentRun<'_> {
    fn drop(&mut self) {
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *slot = None;
        }
    }
}

impl FleetExecutor {
    /// An executor over `fleet`'s hosts, connecting each through `connect`
    /// with the target `credentials` resolved for it.
    ///
    /// Refuses credentials resolved for another operation: pairing them by
    /// position would hand one fleet's secrets to another fleet's hosts.
    pub fn new(
        fleet: &FleetOperation,
        credentials: FleetCredentials,
        connect: HostConnector,
    ) -> Result<Self> {
        if credentials.operation() != fleet.id() {
            return Err(CoreError::Other(format!(
                "fleet credentials are for operation {}, not {}",
                credentials.operation(),
                fleet.id()
            )));
        }
        Ok(Self {
            source: fleet.id(),
            hosts: Mutex::new(vec![None; fleet.len()]),
            fleet: fleet.reopen(),
            credentials,
            connect,
            current: std::sync::Mutex::new(None),
            runs: std::sync::atomic::AtomicU64::new(0),
            observer: None,
            status: None,
            write_connect: None,
        })
    }

    /// Allow staged writes through `connect` (#703), which returns host
    /// executors **without** the read-only wrapper.
    ///
    /// Refused unless the fleet's group has `policy = "canary"`: a
    /// read-only group never gets a writing connection.
    pub fn with_write_connector(mut self, connect: HostConnector) -> Result<Self> {
        if self.fleet.policy() != filar_core::HostGroupPolicy::Canary {
            return Err(CoreError::Other(format!(
                "group \"{}\" is {}: a fleet write needs policy = \"canary\"",
                self.fleet.group_name(),
                self.fleet.policy().as_str()
            )));
        }
        self.write_connect = Some(connect);
        Ok(self)
    }

    /// Report how many hosts are answering, as each operation progresses
    /// (#439). Carries counts only — no host output.
    pub fn with_status(mut self, status: FleetStatusObserver) -> Self {
        self.status = Some(status);
        self
    }

    /// Hand the person-facing view of every operation to `observer` (#438).
    /// The view carries host output: route it to the UI, never the model.
    pub fn with_observer(mut self, observer: FleetObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Register a new run as the one `cancel` stops.
    fn begin_run(&self) -> (CurrentRun<'_>, CancellationToken) {
        let id = self.runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = CancellationToken::new();
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = Some((id, token.clone()));
        (CurrentRun { slot: &self.current, id }, token)
    }

    /// The operation this executor was built from. A caller holding one
    /// executor per fleet checks this against the fleet it is about to run
    /// in, so a command can never go to a composition other than the one
    /// on screen.
    pub fn built_from(&self) -> OperationId {
        self.source
    }

    /// Names of the hosts every command goes to — the radius the gate shows.
    /// A host without credentials is not in it: nothing is sent there.
    pub fn radius(&self) -> Vec<String> {
        self.credentials.participants(&self.fleet)
    }

    /// An executor per member with credentials, `None` for the rest: cached
    /// ones, fresh connections for the others. A host that cannot be
    /// connected gets a stand-in that reports the connection error, so it
    /// lands in the summary as "no contact".
    ///
    /// Only members in `asked` are connected (#718 review): a member the
    /// command does not apply to is never logged into for it.
    async fn executors(&self, asked: &[bool]) -> Vec<Option<Arc<dyn CommandExecutor>>> {
        let cached = self.hosts.lock().await.clone();
        let limit = self.fleet.max_parallel().max(1) as usize;
        let deadline = self.fleet.per_host_timeout();

        let fresh: Vec<(usize, Result<Arc<dyn CommandExecutor>>)> = stream::iter(
            cached
                .iter()
                .enumerate()
                .filter(|(i, slot)| slot.is_none() && asked.get(*i).copied().unwrap_or(false))
                .map(|(i, _)| i)
                .filter_map(|i| self.credentials.ready(i).map(|t| (i, t.clone())))
                .collect::<Vec<_>>(),
        )
        .map(|(i, target)| {
            let connect = Arc::clone(&self.connect);
            async move {
                let name = target.name();
                let conn = match tokio::time::timeout(deadline, connect(target)).await {
                    Ok(result) => result,
                    Err(_) => Err(CoreError::ConnectionLost(format!(
                        "{name}: connecting took longer than {}s",
                        deadline.as_secs()
                    ))),
                };
                (i, conn)
            }
        })
        .buffer_unordered(limit)
        .collect()
        .await;

        let mut slots = self.hosts.lock().await;
        let mut out = cached;
        for (i, conn) in fresh {
            match conn {
                Ok(exec) => {
                    slots[i] = Some(Arc::clone(&exec));
                    out[i] = Some(exec);
                }
                Err(e) => out[i] = Some(Arc::new(Unreachable(e.to_string()))),
            }
        }
        out
    }
}

impl FleetExecutor {
    /// Drop the cached connection of every host whose command failed with
    /// a lost connection, so the next command connects afresh through the
    /// [`HostConnector`] instead of reusing a dead session. Only the exact
    /// executor this run used is dropped — a slot refilled meanwhile keeps
    /// its newer connection.
    async fn evict_lost(
        &self,
        handles: &[filar_core::fleet_op::HostHandle],
        used: &[Option<Arc<dyn CommandExecutor>>],
        report: &crate::fleet_run::FleetRunReport,
    ) {
        let mut slots = self.hosts.lock().await;
        for outcome in report.outcomes() {
            if !matches!(outcome.run(), HostRun::Failed(e) if is_connection_lost(e)) {
                continue;
            }
            let Some(i) = handles.iter().position(|h| *h == outcome.handle()) else {
                continue;
            };
            let same = match (&slots[i], &used[i]) {
                (Some(cached), Some(used)) => Arc::ptr_eq(cached, used),
                _ => false,
            };
            if same {
                slots[i] = None;
            }
        }
    }
}

/// One operation, fanned out and classified, before any fold.
///
/// Carries the run's [`CurrentRun`] guard so a `cancel` during the fold
/// still targets this run's token rather than falling back to forwarding
/// Ctrl-C to every cached host. Found in review.
struct Operated<'a> {
    _current: CurrentRun<'a>,
    op: FleetOperation,
    tasks: Vec<HostTask>,
    report: crate::fleet_run::FleetRunReport,
    result: OperationResult,
    started: std::time::Instant,
}

impl FleetExecutor {
    /// Ask every host `command` as one operation and classify the answers
    /// (#426–#428). Shared by [`run`](CommandExecutor::run) and
    /// [`run_file_check`](Self::run_file_check), which differ only in how
    /// they fold.
    async fn operate(&self, command: &str) -> Result<Operated<'_>> {
        // Who the command applies to (#718): see `applicable_members`. A
        // command that applies to nobody is refused before anyone is
        // contacted.
        let applicable = applicable_members(&self.fleet, command);
        if !applicable.iter().any(|ok| *ok) {
            let reason = self
                .fleet
                .members()
                .first()
                .map(|m| member_catalog(m.target()))
                .unwrap_or(ReadOnlyCatalog::Posix)
                .check(command)
                .err()
                .unwrap_or_else(|| "no member of the fleet".into());
            return Err(CoreError::Other(format!(
                "read-only policy: {reason} — command not sent to any host of the fleet"
            )));
        }

        let started = std::time::Instant::now();
        let (current, cancel) = self.begin_run();
        let mut op = self.fleet.reopen();
        // Cancelled while still connecting: nobody is asked. The hosts with
        // credentials get a stand-in and the fan-out, handed a cancelled
        // token, marks them all `cancelled` without contacting any.
        let executors = tokio::select! {
            biased;
            _ = cancel.cancelled() => (0..op.len())
                .map(|i| {
                    self.credentials
                        .ready(i)
                        .filter(|_| applicable[i])
                        .map(|_| Arc::new(Unreachable(String::new())) as Arc<dyn CommandExecutor>)
                })
                .collect(),
            executors = self.executors(&applicable) => executors,
        };
        let handles: Vec<_> = op.handles().collect();
        let mut tasks = Vec::new();
        let mut not_asked = Vec::new();
        for ((handle, exec), applies) in handles.iter().zip(executors.iter()).zip(&applicable) {
            match exec {
                _ if !applies => not_asked.push((*handle, NotAsked::NotApplicable)),
                Some(exec) => tasks.push(HostTask::new(*handle, Arc::clone(exec), command)),
                None => not_asked.push((*handle, NotAsked::Skipped)),
            }
        }

        let total = op.len();
        let operation = op.id();
        let status = self.status.clone();
        let emit = |answering: usize, running: bool| {
            if let Some(status) = &status {
                status(FleetStatus { operation, answering, total, running, canary: false });
            }
        };
        emit(0, true);
        let mut answering = 0;
        let report = run_on_fleet_observed(&mut op, tasks.clone(), &cancel, &mut |_, run| {
            if matches!(run, HostRun::Answered(_)) {
                answering += 1;
                emit(answering, true);
            }
        })
        .await;
        // A cancelled run still returns its report; only a fan-out that
        // could not start fails here — and the count must stop running then
        // too, or the status bar would show a live operation until the next.
        let report = match report {
            Ok(report) => report,
            Err(error) => {
                emit(answering, false);
                return Err(error);
            }
        };
        emit(report.answered(), false);
        self.evict_lost(&handles, &executors, &report).await;
        let result = OperationResult::build(&op, &report, &not_asked)?;
        Ok(Operated {
            _current: current,
            op,
            tasks,
            report,
            result,
            started,
        })
    }

    /// Run a "file against a reference" check (#440) across the fleet.
    ///
    /// Every host is asked only for the file's SHA-256 — its content is
    /// never read — and the answers are folded against the check's
    /// reference ([`fold_file`]): the summary headline plus who matches,
    /// who differs, whose file is missing. Like [`run`](CommandExecutor::run),
    /// what comes back is safe to hand to the model.
    ///
    /// Exits non-zero when nobody answered or when there was no reference
    /// to compare with. Refuses a check that is not a file check.
    pub async fn run_file_check(&self, check: &FleetCheck) -> Result<CommandResult> {
        let baseline = check.file_baseline().ok_or_else(|| {
            CoreError::Other(format!("fleet check '{}' is not a file check", check.name()))
        })?;
        let mut done = self.operate(&baseline.command()).await?;
        let table = fold_file(baseline, &done.report, &mut done.result)?;
        let summary = done.result.summary();
        // No reference means no comparison happened: a caller that reads
        // only the exit code must not take that for "the fleet matches".
        let compared = !matches!(table.expected(), Expected::Unavailable(_));
        Ok(CommandResult {
            stdout: format!("{}\n{}", summary.headline(), table),
            stderr: String::new(),
            exit_code: Some(if summary.is_failed() || !compared { 1 } else { 0 }),
            duration: done.started.elapsed(),
            cwd: None,
        })
    }
}

impl FleetExecutor {
    /// Whether `command` is a configuration capture for this fleet (#718):
    /// see [`is_capture_for_fleet`].
    fn is_config_capture(&self, command: &str) -> bool {
        is_capture_for_fleet(&self.fleet, command)
    }

    /// Ask every device for its configuration and compare them (#718).
    ///
    /// The command is the one the user approved, sent as it is. What comes
    /// back for the model is the summary headline and the comparison's
    /// counts ([`ConfigFold`](crate::net_config::ConfigFold)) — no
    /// configuration line; the diff goes to the observer, i.e. the UI.
    async fn run_config_comparison(&self, command: &str) -> Result<CommandResult> {
        let mut done = self.operate(command).await?;
        let fold = crate::net_config::fold_configs(command, &done.op, &done.report, &mut done.result)?;
        let summary = done.result.summary();
        if let Some(observer) = &self.observer {
            observer(FleetView::config_comparison(&done.op, self.source, &fold, &summary));
        }
        // Nothing compared (every device failed or printed an error) is a
        // failure too, for a caller reading only the exit code (#718 review).
        let compared = !fold.reference().is_empty();
        Ok(CommandResult {
            stdout: format!("{}\n{}", summary.headline(), fold),
            stderr: String::new(),
            exit_code: Some(if summary.is_failed() || !compared { 1 } else { 0 }),
            duration: done.started.elapsed(),
            cwd: None,
        })
    }
}

/// Whether `command` is a configuration capture for `fleet` (#718): at
/// least one network member's vendor takes it as its whole-configuration
/// command ([`crate::net_config::is_config_capture`]). Such a run takes the
/// counts-only comparison path, and only the members it captures on are
/// asked ([`applicable_members`]) — in a mixed fleet, too.
pub fn is_capture_for_fleet(fleet: &FleetOperation, command: &str) -> bool {
    fleet.members().iter().any(|m| captures(m.target(), command))
}

fn captures(target: &FleetTarget, command: &str) -> bool {
    target
        .as_net()
        .is_some_and(|n| crate::net_config::is_config_capture(n.target.vendor, command))
}

/// Which members `command` is sent to (#718), in composition order.
///
/// - A configuration capture ([`is_capture_for_fleet`]): only the network
///   devices whose vendor takes it as their capture command. A Junos device
///   is not asked `show running-config`, an SSH host is not asked `/export`.
/// - Anything else: the members whose own read-only catalog takes it — the
///   shell's for a host, the vendor's for a device.
///
/// The executor asks exactly these, and the confirmation gate shows them as
/// the radius ([`applicable_radius`]).
pub fn applicable_members(fleet: &FleetOperation, command: &str) -> Vec<bool> {
    if is_capture_for_fleet(fleet, command) {
        fleet.members().iter().map(|m| captures(m.target(), command)).collect()
    } else {
        fleet
            .members()
            .iter()
            .map(|m| member_catalog(m.target()).check(command).is_ok())
            .collect()
    }
}

/// The radius of `command`: members with credentials that it applies to
/// ([`applicable_members`]), by name (#718 review).
pub fn applicable_radius(
    fleet: &FleetOperation,
    credentials: &FleetCredentials,
    command: &str,
) -> Vec<String> {
    let applies = applicable_members(fleet, command);
    let ready = credentials.participants(fleet);
    fleet
        .members()
        .iter()
        .zip(applies)
        .filter(|(m, applies)| *applies && ready.contains(&m.name()))
        .map(|(m, _)| m.name())
        .collect()
}

/// The read-only catalog a fleet member is held to (#718).
pub fn member_catalog(target: &FleetTarget) -> ReadOnlyCatalog {
    match target {
        FleetTarget::Net(member) => ReadOnlyCatalog::Network(member.target.vendor),
        FleetTarget::Ssh(_) | FleetTarget::KubePod(_) | FleetTarget::KubeCluster(_) => {
            ReadOnlyCatalog::Posix
        }
    }
}

#[async_trait::async_trait]
impl CommandExecutor for FleetExecutor {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        if self.is_config_capture(command) {
            return self.run_config_comparison(command).await;
        }
        let check = FleetCheck::ad_hoc(command).map_err(CoreError::Other)?;
        let mut done = self.operate(command).await?;
        let registry = PreprocessorRegistry::with_builtins();
        let table = fold(&check, &done.tasks, &done.report, &mut done.result, &registry)?;
        let summary = done.result.summary();
        if let Some(observer) = &self.observer {
            observer(FleetView::build(&done.op, self.source, command, &done.report, &table, &summary));
        }

        Ok(CommandResult {
            stdout: format!("{}\n{}", summary.headline(), table),
            stderr: String::new(),
            exit_code: Some(if summary.is_failed() { 1 } else { 0 }),
            duration: done.started.elapsed(),
            // Every host has its own working directory; the fleet has none.
            cwd: None,
        })
    }

    async fn cancel(&self) -> Result<()> {
        // A run in flight stops as an operation, and returns what it has.
        let current = self.current.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some((_, token)) = current {
            token.cancel();
            return Ok(());
        }
        let connected: Vec<_> = self.hosts.lock().await.iter().flatten().cloned().collect();
        for exec in connected {
            let _ = exec.cancel().await;
        }
        Ok(())
    }
}

/// Stand-in for a host that could not be connected: every command fails
/// with the connection error, which the result reads as "no contact".
struct Unreachable(String);

#[async_trait::async_trait]
impl CommandExecutor for Unreachable {
    async fn run(&self, _command: &str) -> Result<CommandResult> {
        Err(CoreError::ConnectionLost(self.0.clone()))
    }

    async fn cancel(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use filar_core::config::{HostGroup, SshAuth};
    use filar_core::secrets::StaticSecretProvider;

    use super::*;

    struct Fixed {
        stdout: &'static str,
        runs: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl CommandExecutor for Fixed {
        async fn run(&self, _command: &str) -> Result<CommandResult> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(CommandResult {
                stdout: self.stdout.into(),
                stderr: String::new(),
                exit_code: Some(0),
                duration: std::time::Duration::ZERO,
                cwd: None,
            })
        }
        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    fn fleet(names: &[&str]) -> FleetOperation {
        let group = HostGroup {
            name: "web".into(),
            match_tags: vec!["web".into()],
            max_parallel: 2,
            per_host_timeout_secs: 5,
            ..HostGroup::default()
        };
        let targets: Vec<SshTarget> = names
            .iter()
            .map(|n| SshTarget {
                name: (*n).into(),
                host: format!("{n}.example"),
                port: 22,
                user: "admin".into(),
                auth: SshAuth::Key { path: None, passphrase: None },
                host_key_policy: Default::default(),
                tags: vec!["web".into()],
            })
            .collect();
        FleetOperation::open(&group, &targets)
    }

    /// An executor over `op` where every host has credentials (key auth).
    fn executor(op: &FleetOperation, connect: HostConnector) -> FleetExecutor {
        let creds = FleetCredentials::resolve(op, &StaticSecretProvider::new());
        FleetExecutor::new(op, creds, connect).expect("credentials match the fleet")
    }

    /// Connector: `down` hosts refuse, the rest answer `stdout`; counts
    /// connection attempts and runs.
    fn connector(
        down: &'static [&'static str],
        outputs: &'static [(&'static str, &'static str)],
        attempts: Arc<AtomicUsize>,
        runs: Arc<AtomicUsize>,
    ) -> HostConnector {
        Arc::new(move |target: FleetTarget| {
            attempts.fetch_add(1, Ordering::SeqCst);
            let runs = Arc::clone(&runs);
            Box::pin(async move {
                let name = target.name();
                if down.contains(&name.as_str()) {
                    return Err(CoreError::ConnectionLost(format!("{name}: refused")));
                }
                let stdout = outputs
                    .iter()
                    .find(|(n, _)| *n == name.as_str())
                    .map(|(_, o)| *o)
                    .unwrap_or("same");
                Ok(Arc::new(Fixed { stdout, runs }) as Arc<dyn CommandExecutor>)
            })
        })
    }

    /// A fleet of network devices (#718) under key auth, plus `ssh` hosts.
    fn device_fleet(devices: &[&str], ssh: &[&str]) -> FleetOperation {
        let group = HostGroup {
            name: "core".into(),
            match_tags: vec!["core".into()],
            per_host_timeout_secs: 5,
            ..HostGroup::default()
        };
        let mut targets: Vec<FleetTarget> = devices
            .iter()
            .map(|n| {
                let mut t = filar_core::NetTarget::new(*n, format!("{n}.example"), filar_core::NetVendor::Iosxe, "netops");
                t.auth = filar_core::NetAuth::Agent;
                t.tags = vec!["core".into()];
                t.into()
            })
            .collect();
        targets.extend(ssh.iter().map(|n| {
            FleetTarget::Ssh(SshTarget {
                name: (*n).into(),
                host: format!("{n}.example"),
                port: 22,
                user: "admin".into(),
                auth: SshAuth::Agent,
                host_key_policy: Default::default(),
                tags: vec!["core".into()],
            })
        }));
        FleetOperation::open(&group, &targets)
    }

    #[tokio::test]
    async fn a_configuration_capture_is_compared_and_only_counts_reach_the_model() {
        const BASE: &str = "Building configuration...\n! Last configuration change at 1\nhostname x\nvlan 10\nend\n";
        const DRIFT: &str = "Building configuration...\n! Last configuration change at 2\nhostname x\nvlan 10\nvlan 99\nend\n";
        let op = device_fleet(&["sw1", "sw2", "sw3"], &[]);
        let runs = Arc::new(AtomicUsize::new(0));
        let views = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&views);
        let exec = executor(
            &op,
            connector(&[], &[("sw1", BASE), ("sw2", BASE), ("sw3", DRIFT)], Arc::new(AtomicUsize::new(0)), Arc::clone(&runs)),
        )
        .with_observer(Arc::new(move |v| seen.lock().unwrap().push(v)));
        let out = exec.run("show running-config").await.expect("ran");
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        assert!(out.stdout.contains("1 differs"), "{}", out.stdout);
        assert!(out.stdout.contains("sw3: differs from the reference: +1 / -0 lines"), "{}", out.stdout);
        assert!(!out.stdout.contains("vlan 99"), "configuration lines never reach the model");
        let diff = views.lock().unwrap()[0].config_diff.clone().expect("the person gets the diff");
        assert!(diff.contains("+ vlan 99"), "{diff}");
        // Any other command is folded as before.
        let other = exec.run("show clock").await.expect("ran");
        assert!(!other.stdout.contains("configuration comparison"));
    }

    #[tokio::test]
    async fn a_capture_compares_the_devices_that_take_it_and_asks_no_other() {
        const CFG: &str = "hostname x\nvlan 10\nend\n";
        let group = HostGroup {
            name: "core".into(),
            match_tags: vec!["core".into()],
            per_host_timeout_secs: 5,
            ..HostGroup::default()
        };
        let mut targets: Vec<FleetTarget> = Vec::new();
        for (n, vendor) in [("sw1", filar_core::NetVendor::Iosxe), ("sw2", filar_core::NetVendor::Ios), ("mx1", filar_core::NetVendor::Junos)] {
            let mut t = filar_core::NetTarget::new(n, format!("{n}.example"), vendor, "netops");
            t.auth = filar_core::NetAuth::Agent;
            t.tags = vec!["core".into()];
            targets.push(t.into());
        }
        let op = FleetOperation::open(&group, &targets);
        let runs = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let exec = executor(&op, connector(&[], &[("sw1", CFG), ("sw2", CFG)], Arc::clone(&attempts), Arc::clone(&runs)));
        let out = exec.run("show running-config").await.expect("ran");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "the Junos device is not logged into");
        assert!(out.stdout.contains("configuration comparison"), "{}", out.stdout);
        assert!(out.stdout.contains("mx1: n/a"), "{}", out.stdout);
        assert!(!out.stdout.contains("vlan"), "counts only: {}", out.stdout);
        assert_eq!(out.exit_code, Some(0));
    }

    #[tokio::test]
    async fn a_comparison_with_nothing_compared_exits_non_zero() {
        let op = device_fleet(&["sw1", "sw2"], &[]);
        let exec = executor(
            &op,
            connector(&[], &[("sw1", "Building configuration...\n"), ("sw2", "")], Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))),
        );
        let out = exec.run("show running-config").await.expect("ran");
        assert_eq!(out.exit_code, Some(1), "{}", out.stdout);
    }

    #[tokio::test]
    async fn a_member_whose_catalog_refuses_the_command_is_not_applicable() {
        let op = device_fleet(&["sw1"], &["web-1"]);
        let runs = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let exec = executor(&op, connector(&[], &[], Arc::clone(&attempts), Arc::clone(&runs)));
        let out = exec.run("uname -r").await.expect("the shell host answers");
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the switch is not asked");
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "nor logged into");
        assert_eq!(applicable_radius(&op, &FleetCredentials::resolve(&op, &StaticSecretProvider::new()), "uname -r"), ["web-1"]);
        assert!(out.stdout.contains("1 n/a"), "{}", out.stdout);
        let out = exec.run("show version").await.expect("the switch answers");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(out.stdout.contains("1 n/a"), "{}", out.stdout);
        // Nobody's catalog takes a write: refused before anyone is asked.
        assert!(exec.run("reload").await.is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// More lines than a short answer may have (#505): digest only.
    const LONG_ANSWER: &str =
        "SECRET-LOOKING TEXT\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n";

    #[tokio::test]
    async fn one_run_asks_every_host_and_returns_the_fold_not_the_output() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let exec = executor(
            &fleet(&["web-1", "web-2", "web-3"]),
            connector(&[], &[("web-3", LONG_ANSWER)], attempts.clone(), runs.clone()),
        );
        assert_eq!(exec.radius(), ["web-1", "web-2", "web-3"]);

        let out = exec.run("uname -r").await.expect("fleet run");
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        assert!(out.stdout.contains("3 of 3 hosts answered"), "{}", out.stdout);
        assert!(out.stdout.contains("same on 2 (web-1, web-2)"), "{}", out.stdout);
        assert!(out.stdout.contains("web-3 differs"), "{}", out.stdout);
        assert!(!out.stdout.contains("SECRET-LOOKING"), "a long answer never reaches the model");
        assert!(out.stdout.contains("same on 2 (web-1, web-2):\n  | same\n"), "{}", out.stdout);
        assert_eq!(out.exit_code, Some(0));

        exec.run("uname -r").await.expect("second run");
        assert_eq!(attempts.load(Ordering::SeqCst), 3, "connections are kept");
    }

    #[tokio::test]
    async fn a_file_check_names_the_host_that_differs_from_the_reference() {
        use filar_core::fleet_file_check::{FileBaseline, FileReference};

        const GOLD: &str = "present\naaaaaaaaaaaa5d5c3712955042212316173ccf37be800a0e0fa8a1b5b1e1a5b8  /etc/app.conf\n";
        const DRIFT: &str = "present\nbbbbbbbbbbbb5d5c3712955042212316173ccf37be800a0e0fa8a1b5b1e1a5b8  /etc/app.conf\n";
        let runs = Arc::new(AtomicUsize::new(0));
        let exec = executor(
            &fleet(&["web-1", "web-2", "web-3"]),
            connector(
                &["web-3"],
                &[("web-1", GOLD), ("web-2", DRIFT)],
                Arc::new(AtomicUsize::new(0)),
                runs.clone(),
            ),
        );
        let baseline =
            FileBaseline::new("/etc/app.conf", FileReference::Host("web-1".into())).unwrap();
        let out = exec
            .run_file_check(&FleetCheck::for_file(baseline))
            .await
            .expect("file check runs");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(out.stdout.contains("2 of 3 hosts answered, 1 did not answer"), "{}", out.stdout);
        assert!(out.stdout.contains("matches (1): web-1"), "{}", out.stdout);
        assert!(out.stdout.contains("differs sha256 bbbbbbbbbbbb (1): web-2"), "{}", out.stdout);
        assert!(out.stdout.contains("no verdict: web-3 (no contact)"), "{}", out.stdout);

        assert_eq!(out.exit_code, Some(0));

        // A reference that is not in the fleet means nothing was compared,
        // and the exit code says so.
        let elsewhere =
            FileBaseline::new("/etc/app.conf", FileReference::Host("db-1".into())).unwrap();
        let out = exec
            .run_file_check(&FleetCheck::for_file(elsewhere))
            .await
            .expect("file check runs");
        assert!(out.stdout.contains("db-1 is not in this fleet"), "{}", out.stdout);
        assert_eq!(out.exit_code, Some(1));

        let not_a_file_check = FleetCheck::ad_hoc("uname -r").unwrap();
        assert!(exec.run_file_check(&not_a_file_check).await.is_err());
    }

    #[tokio::test]
    async fn an_unreachable_host_is_no_contact_and_is_retried_next_time() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let exec = executor(
            &fleet(&["web-1", "web-2"]),
            connector(&["web-2"], &[], attempts.clone(), runs.clone()),
        );
        let out = exec.run("uptime").await.expect("fleet run");
        assert!(out.stdout.contains("1 of 2 hosts answered, 1 did not answer"), "{}", out.stdout);
        assert!(out.stdout.contains("no contact"), "{}", out.stdout);

        exec.run("uptime").await.expect("second run");
        assert_eq!(attempts.load(Ordering::SeqCst), 3, "the failed host is tried again");
    }

    /// Answers once, then behaves like a dropped SSH session.
    struct DropsAfterFirst {
        runs: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl CommandExecutor for DropsAfterFirst {
        async fn run(&self, _command: &str) -> Result<CommandResult> {
            if self.runs.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(CommandResult {
                    stdout: "ok".into(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    duration: std::time::Duration::ZERO,
                    cwd: None,
                })
            } else {
                Err(CoreError::ConnectionLost("session closed".into()))
            }
        }
        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_dropped_connection_is_reopened_on_the_next_command() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let connect: HostConnector = Arc::new(move |_t: FleetTarget| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(Arc::new(DropsAfterFirst { runs: Arc::new(AtomicUsize::new(0)) })
                    as Arc<dyn CommandExecutor>)
            })
        });
        let exec = executor(&fleet(&["web-1"]), connect);

        exec.run("uptime").await.expect("first run answers");
        let lost = exec.run("uptime").await.expect("second run reports");
        assert!(lost.stdout.contains("no contact"), "{}", lost.stdout);
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "the dead session is still cached here");

        let back = exec.run("uptime").await.expect("third run");
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "the lost host was reconnected");
        assert!(back.stdout.contains("1 of 1 hosts answered"), "{}", back.stdout);
    }

    #[tokio::test]
    async fn a_write_reaches_no_host() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let exec = executor(
            &fleet(&["web-1", "web-2"]),
            connector(&[], &[], attempts.clone(), runs.clone()),
        );
        for cmd in ["rm -rf /tmp/x", "uname -r && reboot", "cat $(echo /etc/passwd)"] {
            let err = exec.run(cmd).await.expect_err(cmd);
            assert!(err.to_string().contains("not sent to any host"), "{err}");
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 0, "no host was even contacted");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    fn password_target(name: &str) -> SshTarget {
        SshTarget {
            name: name.into(),
            host: format!("{name}.example"),
            port: 22,
            user: "admin".into(),
            auth: SshAuth::Password { password: None },
            host_key_policy: Default::default(),
            tags: vec!["web".into()],
        }
    }

    fn password_fleet(names: &[&str]) -> FleetOperation {
        let group = HostGroup {
            name: "web".into(),
            match_tags: vec!["web".into()],
            max_parallel: 4,
            per_host_timeout_secs: 5,
            ..HostGroup::default()
        };
        let targets: Vec<SshTarget> = names.iter().map(|n| password_target(n)).collect();
        FleetOperation::open(&group, &targets)
    }

    /// `(host, password)` of every connection a connector opened.
    type Seen = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

    /// Records `(host, password)` for every connection it opens.
    fn recording_connector(seen: Seen) -> HostConnector {
        Arc::new(move |target: FleetTarget| {
            let FleetTarget::Ssh(target) = target else {
                panic!("SSH test target expected");
            };
            let password = match &target.auth {
                SshAuth::Password { password } => password.clone(),
                _ => None,
            };
            seen.lock().expect("lock").push((target.name.clone(), password));
            Box::pin(async {
                Ok(Arc::new(Fixed { stdout: "same", runs: Arc::new(AtomicUsize::new(0)) })
                    as Arc<dyn CommandExecutor>)
            })
        })
    }

    #[tokio::test]
    async fn a_host_without_credentials_is_skipped_and_the_fleet_runs_on_the_rest() {
        let op = password_fleet(&["web-1", "web-2", "web-3"]);
        let store = StaticSecretProvider::new();
        store.insert("ssh_target:web-1", "pw-1");
        store.insert("ssh_target:web-3", "pw-3");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let exec = FleetExecutor::new(
            &op,
            FleetCredentials::resolve(&op, &store),
            recording_connector(Arc::clone(&seen)),
        )
        .expect("executor");
        assert_eq!(exec.radius(), ["web-1", "web-3"], "the radius names only who is asked");

        let out = exec.run("uname -r").await.expect("fleet run");
        assert!(out.stdout.contains("2 of 3 hosts answered"), "{}", out.stdout);
        assert!(out.stdout.contains("1 skipped"), "{}", out.stdout);
        assert_eq!(out.exit_code, Some(0), "a skipped host does not fail the fleet");
        let contacted: Vec<String> = seen.lock().expect("lock").iter().map(|(n, _)| n.clone()).collect();
        assert!(!contacted.contains(&"web-2".to_string()), "web-2 was never contacted");
    }

    #[tokio::test]
    async fn each_host_is_connected_with_its_own_secret_only() {
        let op = password_fleet(&["web-1", "web-2"]);
        let store = StaticSecretProvider::new();
        store.insert("ssh_target:web-1", "secret-of-web-1");
        store.insert("ssh_target:web-2", "secret-of-web-2");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let exec = FleetExecutor::new(
            &op,
            FleetCredentials::resolve(&op, &store),
            recording_connector(Arc::clone(&seen)),
        )
        .expect("executor");

        let out = exec.run("uptime").await.expect("fleet run");
        let mut seen = seen.lock().expect("lock").clone();
        seen.sort();
        assert_eq!(
            seen,
            [
                ("web-1".to_string(), Some("secret-of-web-1".to_string())),
                ("web-2".to_string(), Some("secret-of-web-2".to_string())),
            ]
        );
        // What goes back to the agent (and so to the transcript and the
        // model's context) carries no secret.
        assert!(!out.stdout.contains("secret-of"), "{}", out.stdout);
        assert!(!out.stderr.contains("secret-of"), "{}", out.stderr);
    }

    #[test]
    fn credentials_of_another_fleet_are_refused() {
        let first = password_fleet(&["web-1"]);
        let second = password_fleet(&["web-1"]);
        let creds = FleetCredentials::resolve(&first, &StaticSecretProvider::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let refused = FleetExecutor::new(&second, creds, connector(&[], &[], attempts, runs));
        assert!(refused.is_err());
    }

    /// Answers right away, or — with `hang` — only once cancelled.
    struct UntilCancelled {
        hang: bool,
        cancelled: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl CommandExecutor for UntilCancelled {
        async fn run(&self, _command: &str) -> Result<CommandResult> {
            if self.hang {
                self.cancelled.notified().await;
                return Err(CoreError::Other("interrupted".into()));
            }
            Ok(CommandResult {
                stdout: "5.15.0".into(),
                stderr: String::new(),
                exit_code: Some(0),
                duration: std::time::Duration::ZERO,
                cwd: None,
            })
        }
        async fn cancel(&self) -> Result<()> {
            self.cancelled.notify_one();
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancel_stops_the_operation_and_run_returns_the_partial_summary() {
        let op = fleet(&["web-1", "web-2", "web-3"]);
        let connect: HostConnector = Arc::new(|target: FleetTarget| {
            Box::pin(async move {
                Ok(Arc::new(UntilCancelled {
                    hang: target.name() != "web-1",
                    cancelled: tokio::sync::Notify::new(),
                }) as Arc<dyn CommandExecutor>)
            })
        });
        let seen: Arc<std::sync::Mutex<Vec<FleetStatus>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let exec = Arc::new(
            executor(&op, connect)
                .with_status(Arc::new(move |status| sink.lock().expect("lock").push(status))),
        );

        let running = tokio::spawn({
            let exec = Arc::clone(&exec);
            async move { exec.run("uname -r").await }
        });
        // web-1 answers, web-2 starts and hangs; web-3 waits in the queue
        // (max_parallel is 2).
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        exec.cancel().await.expect("cancel");

        let out = running.await.expect("join").expect("run returns after a cancel");
        assert!(out.stdout.contains("1 of 3 hosts answered"), "{}", out.stdout);
        assert!(out.stdout.contains("1 ok, 2 cancelled"), "{}", out.stdout);
        assert_eq!(out.exit_code, Some(0), "a cancelled operation is not a failed one");
        // The status bar's count stops running when the operation is
        // cancelled (#439), with the one host that answered.
        let last = *seen.lock().expect("lock").last().expect("a status");
        assert_eq!((last.answering, last.running), (1, false));
    }

    #[tokio::test]
    async fn a_finished_run_leaves_nothing_for_cancel_to_stop() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let exec = executor(&fleet(&["web-1"]), connector(&[], &[], attempts, runs));
        exec.run("uptime").await.expect("run");
        assert!(exec.current.lock().expect("lock").is_none(), "the finished run cleared itself");
        exec.cancel().await.expect("cancel with no run in flight");
    }

    #[tokio::test]
    async fn the_person_gets_every_sample_the_model_only_short_ones() {
        use crate::fleet_result::HostState;
        use crate::fleet_view::GroupRole;
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let seen: Arc<std::sync::Mutex<Vec<FleetView>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let exec = executor(
            &fleet(&["web-1", "web-2", "web-3", "web-4"]),
            connector(&["web-4"], &[("web-3", "6.1.0-other")], attempts, runs),
        )
        .with_observer(Arc::new(move |view| sink.lock().expect("lock").push(view)));

        let out = exec.run("uname -r").await.expect("fleet run");
        let views = seen.lock().expect("lock");
        let view = views.first().expect("one view per operation");
        assert_eq!(view.command, "uname -r");
        assert_eq!(view.headline, out.stdout.lines().next().expect("headline"));

        // Aggregate: one sample per group, not one output per host.
        assert_eq!(view.groups.len(), 2);
        assert_eq!(view.groups[0].hosts, ["web-1", "web-2"]);
        assert_eq!(view.groups[0].role, GroupRole::Baseline);
        assert_eq!(view.groups[0].sample, "same");
        assert_eq!(view.groups[1].hosts, ["web-3"]);
        assert_eq!(view.groups[1].role, GroupRole::Differs);
        assert_eq!(view.groups[1].sample, "6.1.0-other");
        // The silent host is listed apart, not lost.
        assert_eq!(view.dropped.len(), 1);
        assert_eq!(view.dropped[0].host, "web-4");
        assert_eq!(view.dropped[0].state, HostState::NoContact);

        // The model is quoted the short answers (#505), as data.
        assert!(out.stdout.contains("web-3 differs:\n  | 6.1.0-other\n"), "{}", out.stdout);
    }

    #[tokio::test]
    async fn the_answering_count_grows_as_hosts_answer() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let seen: Arc<std::sync::Mutex<Vec<FleetStatus>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let exec = executor(
            &fleet(&["web-1", "web-2", "web-3"]),
            connector(&["web-3"], &[], attempts, runs),
        )
        .with_status(Arc::new(move |status| sink.lock().expect("lock").push(status)));

        exec.run("uptime").await.expect("fleet run");
        let seen = seen.lock().expect("lock");
        let counts: Vec<(usize, bool)> = seen.iter().map(|s| (s.answering, s.running)).collect();
        // Starts at zero, counts each answer as it arrives, ends with the
        // total — the unreachable host is not alive.
        assert_eq!(counts, [(0, true), (1, true), (2, true), (2, false)]);
        assert!(seen.iter().all(|s| s.total == 3));
        assert!(seen.windows(2).all(|w| w[0].operation == w[1].operation));
    }
}
