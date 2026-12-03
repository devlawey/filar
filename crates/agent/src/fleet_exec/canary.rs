//! Executing a canary write plan (#703).
//!
//! Stage 1 runs the command on the canary host alone, with a read-only
//! snapshot before and after when the plan has one; stage 2 fans it out to
//! the remaining hosts. Any stop in stage 1 — a non-zero exit, a snapshot
//! that differs from the expected one, a host timeout, a cancel — means
//! stage 2 is never entered: the remaining hosts receive nothing.
//!
//! **Confirmation is the caller's.** [`FleetExecutor::run_canary`] runs
//! only after the user approved stage 1, and [`FleetExecutor::run_rest`]
//! only after stage 2 was approved in a window that showed the canary's
//! report; [`FleetExecutor::run_write_plan`] takes the stage-2 confirmation
//! as a callback. Nothing here asks or decides on the user's behalf.
//!
//! A cancel stops the stage in flight but does not undo what already ran
//! ([`CANCEL_NOTE`]).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;

use filar_core::error::{CoreError, Result};
use filar_core::fleet_checks::FleetCheck;
use filar_transport::{CommandExecutor, CommandResult};

use super::{FleetExecutor, HostConnector, Unreachable};
use crate::fleet_canary::{bounded, CanaryReport, CanaryStop, CANCEL_NOTE};
use crate::fleet_fold::fold;
use crate::fleet_result::{HostState, NotAsked, OperationResult};
use crate::fleet_run::{run_on_fleet_observed, HostTask};
use crate::fleet_view::FleetView;
use crate::fleet_write::FleetWritePlan;
use crate::preprocess::PreprocessorRegistry;

/// How a staged write ended.
#[derive(Debug)]
pub enum WriteRun {
    /// The canary stopped the run; no other host received the command.
    Stopped(CanaryReport),
    /// The canary passed, but the user declined stage 2; the canary's
    /// change stays as it is.
    Declined(CanaryReport),
    /// Both stages ran. `rest` is `None` for a fleet of one.
    Completed {
        /// The canary stage.
        canary: CanaryReport,
        /// The summary and fold of stage 2, safe for the model.
        rest: Option<CommandResult>,
    },
}

/// One command on one host, under a deadline and the stage's cancel.
enum Step {
    Done(CommandResult),
    TimedOut,
    Cancelled,
    Failed(CoreError),
}

async fn step(
    exec: &Arc<dyn CommandExecutor>,
    command: &str,
    deadline: Duration,
    cancel: &CancellationToken,
) -> Step {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = exec.cancel().await;
            Step::Cancelled
        }
        result = tokio::time::timeout(deadline, exec.run(command)) => match result {
            Ok(Ok(result)) => Step::Done(result),
            Ok(Err(error)) => Step::Failed(error),
            Err(_) => {
                let _ = exec.cancel().await;
                Step::TimedOut
            }
        },
    }
}

impl FleetExecutor {
    fn write_connector(&self) -> Result<&HostConnector> {
        self.write_connect.as_ref().ok_or_else(|| {
            CoreError::Other(
                "this fleet has no write connection: staged writes need a canary group".into(),
            )
        })
    }

    /// Check that every host of `plan` is in this fleet's radius, so a plan
    /// built for another composition cannot reach these hosts.
    fn check_plan(&self, plan: &FleetWritePlan) -> Result<()> {
        let radius = self.radius();
        let outside = std::iter::once(plan.canary_host())
            .chain(plan.rest().iter().map(String::as_str))
            .find(|host| !radius.iter().any(|r| r == host));
        match outside {
            Some(host) => Err(CoreError::Other(format!(
                "canary write plan: host \"{host}\" is not in this fleet's radius"
            ))),
            None => Ok(()),
        }
    }

    /// Stage 1: run `plan`'s command on its canary host alone and judge it.
    ///
    /// Call only after the user approved stage 1. With a snapshot in the
    /// plan, the snapshot runs before and after the command; a failed
    /// snapshot before stops the stage **before** the command runs. The
    /// report goes to the observer (the UI) whole; the model should get
    /// only [`CanaryReport::headline`].
    pub async fn run_canary(&self, plan: &FleetWritePlan) -> Result<CanaryReport> {
        let connect = Arc::clone(self.write_connector()?);
        self.check_plan(plan)?;
        let index = self
            .fleet
            .members()
            .iter()
            .position(|m| m.name() == plan.canary_host())
            .ok_or_else(|| CoreError::Other("canary host is not a fleet member".into()))?;
        let target = self
            .credentials
            .ready(index)
            .cloned()
            .ok_or_else(|| CoreError::Other("canary host has no credentials".into()))?;
        let (_current, cancel) = self.begin_run();
        let deadline = self.fleet.per_host_timeout();
        // The status bar (#705): `canary 0/N` while the canary runs, then
        // `canary 1/N` when it answered — N is the whole fleet.
        let operation = self.fleet.reopen().id();
        let total = self.fleet.len();
        let emit = |answering: usize, running: bool| {
            if let Some(status) = &self.status {
                status(crate::fleet_view::FleetStatus {
                    operation,
                    answering,
                    total,
                    running,
                    canary: true,
                });
            }
        };
        emit(0, true);
        let report = self
            .canary_stage(plan, connect, target, deadline, &cancel)
            .await;
        emit(usize::from(report.exit_code.is_some()), false);
        if let Some(observer) = &self.observer {
            observer(FleetView::canary_only(operation, self.source, report.clone()));
        }
        Ok(report)
    }

    async fn canary_stage(
        &self,
        plan: &FleetWritePlan,
        connect: HostConnector,
        target: filar_core::fleet_op::FleetTarget,
        deadline: Duration,
        cancel: &CancellationToken,
    ) -> CanaryReport {
        let mut report = CanaryReport::start(plan);
        let exec = tokio::select! {
            biased;
            _ = cancel.cancelled() => return report.stopped(CanaryStop::Cancelled),
            conn = tokio::time::timeout(deadline, connect(target)) => match conn {
                Ok(Ok(exec)) => exec,
                Ok(Err(error)) => return report.stopped(CanaryStop::Failed(error.to_string())),
                Err(_) => return report.stopped(CanaryStop::HostTimeout(deadline)),
            },
        };

        if let Some(spec) = plan.snapshot() {
            match step(&exec, &spec.command, deadline, cancel).await {
                Step::Done(r) if r.exit_code == Some(0) => report.before = Some(bounded(&r.stdout)),
                Step::Done(r) => {
                    return report.stopped(CanaryStop::SnapshotFailed(format!(
                        "before the command, exit {:?}",
                        r.exit_code
                    )))
                }
                Step::TimedOut => return report.stopped(CanaryStop::HostTimeout(deadline)),
                Step::Cancelled => return report.stopped(CanaryStop::Cancelled),
                Step::Failed(e) => {
                    return report.stopped(CanaryStop::SnapshotFailed(format!(
                        "before the command: {e}"
                    )))
                }
            }
        }

        match step(&exec, plan.command(), deadline, cancel).await {
            Step::Done(r) => {
                report.stdout = bounded(&r.stdout);
                report.stderr = bounded(&r.stderr);
                report.exit_code = r.exit_code;
            }
            Step::TimedOut => return report.stopped(CanaryStop::HostTimeout(deadline)),
            Step::Cancelled => return report.stopped(CanaryStop::Cancelled),
            Step::Failed(e) => return report.stopped(CanaryStop::Failed(e.to_string())),
        }

        let mut full_after = None;
        if let Some(spec) = plan.snapshot() {
            let after_failed = match step(&exec, &spec.command, deadline, cancel).await {
                Step::Done(r) if r.exit_code == Some(0) => {
                    report.after = Some(bounded(&r.stdout));
                    full_after = Some(r.stdout);
                    None
                }
                Step::Done(r) => Some(CanaryStop::SnapshotFailed(format!(
                    "after the command, exit {:?}",
                    r.exit_code
                ))),
                Step::TimedOut => Some(CanaryStop::HostTimeout(deadline)),
                Step::Cancelled => Some(CanaryStop::Cancelled),
                Step::Failed(e) => Some(CanaryStop::SnapshotFailed(format!(
                    "after the command: {e}"
                ))),
            };
            if let Some(stop) = after_failed {
                // A failed command outranks a failed snapshot after it.
                let judged = report.judge(plan, None);
                return if judged.exit_code == Some(0) { judged.stopped(stop) } else { judged };
            }
        }
        report.judge(plan, full_after.as_deref())
    }

    /// Stage 2: fan `plan`'s command out to the remaining hosts.
    ///
    /// Call only after the user approved stage 2 in a window that showed
    /// `canary`. Refused unless `canary` is this plan's canary and it
    /// passed. Returns the canary's headline, the summary and the fold —
    /// safe for the model; the view (with the canary report) goes to the
    /// observer.
    pub async fn run_rest(&self, plan: &FleetWritePlan, canary: &CanaryReport) -> Result<CommandResult> {
        if !canary.passed() || canary.host != plan.canary_host() || canary.command != plan.command() {
            return Err(CoreError::Other(
                "stage 2 needs a passed canary of this plan; nothing was sent".into(),
            ));
        }
        let connect = Arc::clone(self.write_connector()?);
        self.check_plan(plan)?;
        let check = FleetCheck::ad_hoc(plan.command()).map_err(CoreError::Other)?;
        let started = std::time::Instant::now();
        let (_current, cancel) = self.begin_run();
        let mut op = self.fleet.reopen();
        let deadline = op.per_host_timeout();
        let limit = op.max_parallel().max(1) as usize;
        let handles: Vec<_> = op.handles().collect();

        // Stage 2's count includes the canary, which already answered; it is
        // published before the hosts are connected, so a slow connection
        // never leaves the bar on the finished canary stage (#773 review).
        let operation = op.id();
        let total = op.len();
        let emit = |answering: usize, running: bool| {
            if let Some(status) = &self.status {
                status(crate::fleet_view::FleetStatus {
                    operation,
                    answering,
                    total,
                    running,
                    canary: false,
                });
            }
        };
        emit(1, true);
        let wanted: Vec<(usize, filar_core::fleet_op::FleetTarget)> = op
            .members()
            .iter()
            .enumerate()
            .filter(|(_, m)| plan.rest().iter().any(|r| *r == m.name()))
            .filter_map(|(i, _)| self.credentials.ready(i).map(|t| (i, t.clone())))
            .collect();
        let connected: Vec<(usize, Arc<dyn CommandExecutor>)> = tokio::select! {
            biased;
            _ = cancel.cancelled() => wanted
                .iter()
                .map(|(i, _)| (*i, Arc::new(Unreachable(String::new())) as Arc<dyn CommandExecutor>))
                .collect(),
            conns = stream::iter(wanted.clone())
                .map(|(i, target)| {
                    let connect = Arc::clone(&connect);
                    async move {
                        let name = target.name();
                        let exec = match tokio::time::timeout(deadline, connect(target)).await {
                            Ok(Ok(exec)) => exec,
                            Ok(Err(e)) => Arc::new(Unreachable(e.to_string())) as Arc<dyn CommandExecutor>,
                            Err(_) => Arc::new(Unreachable(format!(
                                "{name}: connecting took longer than {}s",
                                deadline.as_secs()
                            ))) as Arc<dyn CommandExecutor>,
                        };
                        (i, exec)
                    }
                })
                .buffer_unordered(limit)
                .collect::<Vec<_>>() => conns,
        };

        let mut tasks = Vec::new();
        let mut not_asked = Vec::new();
        for (i, handle) in handles.iter().enumerate() {
            match connected.iter().find(|(j, _)| *j == i) {
                Some((_, exec)) => tasks.push(HostTask::new(*handle, Arc::clone(exec), plan.command())),
                // The canary host (already done) and hosts without
                // credentials are not asked in this stage.
                None => not_asked.push((*handle, NotAsked::Skipped)),
            }
        }
        let mut answering = 1;
        let report = run_on_fleet_observed(&mut op, tasks.clone(), &cancel, &mut |_, run| {
            if matches!(run, crate::fleet_run::HostRun::Answered(_)) {
                answering += 1;
                emit(answering, true);
            }
        })
        .await;
        emit(answering, false);
        let report = report?;
        let mut result = OperationResult::build(&op, &report, &not_asked)?;
        let registry = PreprocessorRegistry::with_builtins();
        let table = fold(&check, &tasks, &report, &mut result, &registry)?;
        let summary = result.summary();
        if let Some(observer) = &self.observer {
            let mut view = FleetView::build(&op, self.source, plan.command(), &report, &table, &summary);
            view.canary = Some(canary.clone());
            observer(view);
        }
        let mut stdout = format!("{}\n{}\n{}", canary.headline(), summary.headline(), table);
        if summary.count(HostState::Cancelled) > 0 {
            stdout.push('\n');
            stdout.push_str(CANCEL_NOTE);
        }
        Ok(CommandResult {
            stdout,
            stderr: String::new(),
            exit_code: Some(if summary.is_failed() { 1 } else { 0 }),
            duration: started.elapsed(),
            cwd: None,
        })
    }

    /// Both stages in order: the canary, then — only if it passed and
    /// `confirm_rest` approves it after seeing the report — the rest.
    ///
    /// Call only after the user approved stage 1. A stopped canary never
    /// reaches `confirm_rest`, and the remaining hosts receive nothing.
    pub async fn run_write_plan<F, Fut>(&self, plan: &FleetWritePlan, confirm_rest: F) -> Result<WriteRun>
    where
        F: FnOnce(CanaryReport) -> Fut,
        Fut: Future<Output = bool>,
    {
        let canary = self.run_canary(plan).await?;
        if !canary.passed() {
            return Ok(WriteRun::Stopped(canary));
        }
        if plan.rest().is_empty() {
            return Ok(WriteRun::Completed { canary, rest: None });
        }
        if !confirm_rest(canary.clone()).await {
            return Ok(WriteRun::Declined(canary));
        }
        let rest = self.run_rest(plan, &canary).await?;
        Ok(WriteRun::Completed { canary, rest: Some(rest) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use filar_core::config::{HostGroup, SshAuth, SshTarget};
    use filar_core::fleet_op::{FleetOperation, FleetTarget};
    use filar_core::secrets::StaticSecretProvider;
    use filar_core::{CanaryRequirement, CanarySettings, HostGroupPolicy};

    use super::*;
    use crate::fleet_canary::CanaryVerdict;
    use crate::fleet_creds::FleetCredentials;
    use crate::fleet_write::SnapshotSpec;

    const SNAP: &str = "systemctl is-active nginx";
    const WRITE: &str = "systemctl restart nginx";

    type Log = Arc<StdMutex<Vec<(String, String)>>>;

    /// A host whose state changes when the write runs: the snapshot answers
    /// `before` until then and `after` once it ran.
    struct Host {
        name: String,
        log: Log,
        exit: i32,
        delay: Option<Duration>,
        after: &'static str,
        changed: StdMutex<bool>,
    }

    #[async_trait::async_trait]
    impl CommandExecutor for Host {
        async fn run(&self, command: &str) -> Result<CommandResult> {
            self.log
                .lock()
                .unwrap()
                .push((self.name.clone(), command.to_string()));
            let ok = |stdout: &str, exit: i32| {
                Ok(CommandResult {
                    stdout: stdout.into(),
                    stderr: String::new(),
                    exit_code: Some(exit),
                    duration: Duration::ZERO,
                    cwd: None,
                })
            };
            if command == SNAP {
                let changed = *self.changed.lock().unwrap();
                return ok(if changed { self.after } else { "inactive" }, 0);
            }
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            *self.changed.lock().unwrap() = true;
            ok("restarted", self.exit)
        }
        async fn cancel(&self) -> Result<()> {
            Ok(())
        }
    }

    fn group(policy: HostGroupPolicy, requires: Option<Vec<CanaryRequirement>>) -> HostGroup {
        HostGroup {
            name: "web".into(),
            match_tags: vec!["web".into()],
            policy,
            max_parallel: 2,
            per_host_timeout_secs: 1,
            canary: if policy == HostGroupPolicy::Canary {
                CanarySettings {
                    canary_host: Some("web-2".into()),
                    canary_requires: requires,
                    stage_confirm: None,
                }
            } else {
                CanarySettings::default()
            },
            ..HostGroup::default()
        }
    }

    fn fleet(group: &HostGroup) -> FleetOperation {
        let targets: Vec<SshTarget> = ["web-1", "web-2", "web-3"]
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
        FleetOperation::open(group, &targets)
    }

    /// Writing connector: the canary answers `canary_exit` after
    /// `canary_delay`, its snapshot then reads `after`; the rest exit 0.
    fn connector(log: Log, canary_exit: i32, canary_delay: Option<Duration>, after: &'static str) -> HostConnector {
        Arc::new(move |target: FleetTarget| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                let name = target.name();
                let canary = name == "web-2";
                Ok(Arc::new(Host {
                    name,
                    log,
                    exit: if canary { canary_exit } else { 0 },
                    delay: if canary { canary_delay } else { None },
                    after,
                    changed: StdMutex::new(false),
                }) as Arc<dyn CommandExecutor>)
            })
        })
    }

    fn read_connector() -> HostConnector {
        Arc::new(|_| Box::pin(async { Err(CoreError::Other("reads are not used here".into())) }))
    }

    fn executor(op: &FleetOperation, write: HostConnector) -> FleetExecutor {
        let creds = FleetCredentials::resolve(op, &StaticSecretProvider::new());
        FleetExecutor::new(op, creds, read_connector())
            .unwrap()
            .with_write_connector(write)
            .expect("a canary group accepts a write connector")
    }

    fn members(op: &FleetOperation) -> Vec<String> {
        op.members().iter().map(|m| m.name()).collect()
    }

    fn plan(op: &FleetOperation, group: &HostGroup, expected: Option<&str>) -> FleetWritePlan {
        let snapshot = SnapshotSpec {
            command: SNAP.into(),
            expected_after: expected.map(str::to_string),
        };
        FleetWritePlan::new(WRITE, group, &members(op), Some(snapshot)).unwrap()
    }

    /// Hosts other than the canary that received anything.
    fn others(log: &Log) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| h != "web-2")
            .map(|(h, c)| format!("{h}: {c}"))
            .collect()
    }

    #[tokio::test]
    async fn a_passed_canary_then_approved_rest_reaches_every_host() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let log: Log = Arc::default();
        let views = Arc::new(StdMutex::new(Vec::new()));
        let seen = Arc::clone(&views);
        let exec = executor(&op, connector(Arc::clone(&log), 0, None, "active"))
            .with_observer(Arc::new(move |v| seen.lock().unwrap().push(v)));
        let p = plan(&op, &g, None);

        let shown = Arc::new(StdMutex::new(None));
        let shown_in = Arc::clone(&shown);
        let run = exec
            .run_write_plan(&p, |report| async move {
                *shown_in.lock().unwrap() = Some(report);
                true
            })
            .await
            .unwrap();
        let WriteRun::Completed { canary, rest: Some(rest) } = run else {
            panic!("both stages should run: {run:?}");
        };
        assert!(canary.passed());
        assert_eq!(canary.before.as_deref(), Some("inactive"));
        assert_eq!(canary.after.as_deref(), Some("active"));
        assert_eq!(canary.diff.as_deref(), Some("- inactive\n+ active"));
        // The stage-2 window saw the canary's report.
        assert_eq!(shown.lock().unwrap().as_ref(), Some(&canary));

        // The canary ran snapshot, command, snapshot — in that order.
        let canary_log: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| h == "web-2")
            .map(|(_, c)| c.clone())
            .collect();
        assert_eq!(canary_log, [SNAP, WRITE, SNAP]);
        let mut rest_hosts = others(&log);
        rest_hosts.sort();
        assert_eq!(rest_hosts, [format!("web-1: {WRITE}"), format!("web-3: {WRITE}")]);

        // The model's text: the canary's headline (no output of its own),
        // then the usual summary and fold of stage 2.
        assert!(rest.stdout.starts_with("Canary web-2: passed (exit 0)."), "{}", rest.stdout);
        assert!(rest.stdout.contains("same on 2 (web-1, web-3)"), "{}", rest.stdout);
        // The UI got the canary on its own, then stage 2 with the canary.
        let views = views.lock().unwrap();
        assert_eq!(views.len(), 2);
        assert!(views.iter().all(|v| v.canary.as_ref() == Some(&canary)));
    }

    async fn stopped(exec: &FleetExecutor, p: &FleetWritePlan) -> CanaryStop {
        let asked = Arc::new(StdMutex::new(false));
        let asked_in = Arc::clone(&asked);
        let run = exec
            .run_write_plan(p, |_| async move {
                *asked_in.lock().unwrap() = true;
                true
            })
            .await
            .unwrap();
        assert!(!*asked.lock().unwrap(), "a stopped canary must not reach the stage-2 window");
        match run {
            WriteRun::Stopped(CanaryReport { verdict: CanaryVerdict::Stopped(stop), .. }) => stop,
            other => panic!("expected a stop, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_non_zero_exit_stops_the_run() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 2, None, "failed"));
        let stop = stopped(&exec, &plan(&op, &g, None)).await;
        assert_eq!(stop, CanaryStop::NonZeroExit(Some(2)));
        assert!(others(&log).is_empty(), "{:?}", others(&log));
    }

    #[tokio::test]
    async fn a_snapshot_that_differs_from_the_expected_one_stops_the_run() {
        let g = group(
            HostGroupPolicy::Canary,
            Some(vec![CanaryRequirement::ExitZero, CanaryRequirement::SnapshotMatches]),
        );
        let op = fleet(&g);
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 0, None, "failed"));
        let stop = stopped(&exec, &plan(&op, &g, Some("active"))).await;
        assert_eq!(stop, CanaryStop::SnapshotMismatch);
        assert!(others(&log).is_empty(), "{:?}", others(&log));

        // The same plan passes when the state matches.
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 0, None, "active"));
        let report = exec.run_canary(&plan(&op, &g, Some("active"))).await.unwrap();
        assert!(report.passed(), "{report:?}");
    }

    #[tokio::test]
    async fn a_snapshot_longer_than_the_display_bound_is_compared_in_full() {
        // #771 review: the report keeps a bounded copy, the comparison
        // must use what the host printed.
        let long: &'static str =
            Box::leak("y".repeat(crate::fleet_canary::MAX_CANARY_TEXT + 50).into_boxed_str());
        let g = group(
            HostGroupPolicy::Canary,
            Some(vec![CanaryRequirement::ExitZero, CanaryRequirement::SnapshotMatches]),
        );
        let op = fleet(&g);
        let exec = executor(&op, connector(Arc::default(), 0, None, long));
        let report = exec.run_canary(&plan(&op, &g, Some(long))).await.unwrap();
        assert!(report.passed(), "{:?}", report.verdict);
        assert_eq!(report.snapshot_matched, Some(true));
        assert!(report.after.as_ref().unwrap().len() < long.len(), "the display copy is bounded");
    }

    #[tokio::test]
    async fn a_host_timeout_stops_the_run() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 0, Some(Duration::from_secs(5)), "active"));
        let stop = stopped(&exec, &plan(&op, &g, None)).await;
        assert_eq!(stop, CanaryStop::HostTimeout(Duration::from_secs(1)));
        assert!(others(&log).is_empty(), "{:?}", others(&log));
    }

    #[tokio::test]
    async fn a_cancel_stops_the_run_and_says_nothing_is_rolled_back() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 0, Some(Duration::from_millis(800)), "active"));
        let p = plan(&op, &g, None);
        let (stop, ()) = tokio::join!(stopped(&exec, &p), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            exec.cancel().await.unwrap();
        });
        assert_eq!(stop, CanaryStop::Cancelled);
        assert!(stop.line().contains("not rolled back"), "{}", stop.line());
        assert!(others(&log).is_empty(), "{:?}", others(&log));
    }

    #[tokio::test]
    async fn a_declined_stage_two_sends_nothing_further() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 0, None, "active"));
        let run = exec
            .run_write_plan(&plan(&op, &g, None), |_| async { false })
            .await
            .unwrap();
        assert!(matches!(run, WriteRun::Declined(ref c) if c.passed()), "{run:?}");
        assert!(others(&log).is_empty(), "{:?}", others(&log));
    }

    #[tokio::test]
    async fn stage_two_refuses_a_stopped_canary() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let log: Log = Arc::default();
        let exec = executor(&op, connector(Arc::clone(&log), 1, None, "failed"));
        let p = plan(&op, &g, None);
        let report = exec.run_canary(&p).await.unwrap();
        assert!(!report.passed());
        let err = exec.run_rest(&p, &report).await.unwrap_err().to_string();
        assert!(err.contains("needs a passed canary"), "{err}");
        assert!(others(&log).is_empty(), "{:?}", others(&log));
    }

    #[tokio::test]
    async fn a_read_only_group_never_gets_a_write_connection() {
        let g = group(HostGroupPolicy::ReadOnly, None);
        let op = fleet(&g);
        let creds = FleetCredentials::resolve(&op, &StaticSecretProvider::new());
        let exec = FleetExecutor::new(&op, creds, read_connector()).unwrap();
        let err = match exec.with_write_connector(connector(Arc::default(), 0, None, "x")) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("a read-only group must refuse a write connector"),
        };
        assert!(err.contains("policy = \"canary\""), "{err}");
    }

    #[tokio::test]
    async fn an_unreachable_canary_stops_before_the_command() {
        let g = group(HostGroupPolicy::Canary, None);
        let op = fleet(&g);
        let failing: HostConnector = Arc::new(|_| {
            Box::pin(async { Err(CoreError::ConnectionLost("refused".into())) })
        });
        let creds = FleetCredentials::resolve(&op, &StaticSecretProvider::new());
        let down = FleetExecutor::new(&op, creds, read_connector())
            .unwrap()
            .with_write_connector(failing)
            .unwrap();
        let report = down.run_canary(&plan(&op, &g, None)).await.unwrap();
        assert!(matches!(report.verdict, CanaryVerdict::Stopped(CanaryStop::Failed(_))), "{report:?}");
        assert!(report.exit_code.is_none(), "the command never ran");
    }
}
