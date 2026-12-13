//! Read-only fleets over typed Kubernetes API calls (#568).
//!
//! Composition is discovered once and frozen in [`FleetOperation`]. Every
//! operation reopens that snapshot, binds the same typed call to each member,
//! redacts each answer, and exposes only the existing difference fold to the
//! model. No shell command or `CommandExecutor` adapter is involved.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use filar_core::{
    CoreError, FleetCheck, FleetOperation, FleetTarget, HostGroup, KubeCluster, KubePodRef,
    KubeScopeRef, OperationId, Result, SecretProvider,
};
use filar_transport::{ClusterApi, KubeClusterApi, PodInfo};
use futures::stream::{self, FuturesUnordered, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::fleet_fold::{fold_uniform, FoldedTable};
use crate::fleet_gate::{radius_line, ApprovalScope, FleetGate};
use crate::fleet_result::OperationResult;
use crate::fleet_run::{FleetRunReport, HostRun};
use crate::fleet_view::{FleetStatus, FleetView};
use crate::kube_tools::{bind_fleet_call, KubeToolCall, KubeToolExecutor};
use crate::preprocess::PreprocessorRegistry;

/// A configured cluster and the read-only API/redaction sources used for it.
#[derive(Clone)]
pub struct KubeFleetCluster {
    target: KubeCluster,
    api: Arc<dyn ClusterApi>,
    secrets: Arc<dyn SecretProvider>,
}

impl KubeFleetCluster {
    /// Bind an already connected read-only API to its configured target.
    ///
    /// A fleet only ever gets [`ClusterApi`]: write access
    /// ([`filar_transport::ClusterWriteApi`], #638) does not fit here, so a
    /// fleet cannot write by type.
    ///
    /// ```compile_fail
    /// # use std::sync::Arc;
    /// # fn fleet(write: Arc<dyn filar_transport::ClusterWriteApi>) {
    /// let _ = filar_agent::KubeFleetCluster::new(
    ///     filar_core::KubeCluster::default(),
    ///     write,
    ///     Arc::new(filar_core::StaticSecretProvider::new()),
    /// );
    /// # }
    /// ```
    pub fn new(
        target: KubeCluster,
        api: Arc<dyn ClusterApi>,
        secrets: Arc<dyn SecretProvider>,
    ) -> Self {
        Self {
            target,
            api,
            secrets,
        }
    }

    /// Connect a configured target through the standard read-only transport.
    pub async fn connect(target: KubeCluster, secrets: Arc<dyn SecretProvider>) -> Result<Self> {
        let api = KubeClusterApi::connect(&target).await?;
        Ok(Self::new(target, Arc::new(api), secrets))
    }
}

/// Proof that the caller explicitly approved one call over one frozen fleet.
///
/// The fields are private and the token is consumed by execution, so a call
/// cannot be substituted or an approval reused for a later operation.
#[derive(Debug)]
pub struct KubeFleetApproval {
    fleet: OperationId,
    call: KubeToolCall,
}

/// A frozen Kubernetes fleet and the cluster APIs needed to question it.
pub struct KubeFleet {
    fleet: FleetOperation,
    clusters: BTreeMap<String, KubeFleetCluster>,
}

impl KubeFleet {
    /// Discover and freeze the group's members with a per-cluster deadline.
    ///
    /// A selector freezes ready pods in cluster configuration order. Without a
    /// selector, each configured cluster/namespace scope is one member and no
    /// discovery request is needed.
    pub async fn open(group: &HostGroup, clusters: Vec<KubeFleetCluster>) -> Result<Self> {
        Self::open_until(group, clusters, &CancellationToken::new()).await
    }

    /// [`open`](Self::open) with cancellation of in-flight discovery requests.
    pub async fn open_until(
        group: &HostGroup,
        clusters: Vec<KubeFleetCluster>,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        group.validate()?;
        let kube = group.kube.as_ref().ok_or_else(|| {
            CoreError::Config(format!(
                "host_groups: \"{}\": Kubernetes fleet requires kube selection",
                group.name
            ))
        })?;
        let mut selected = Vec::with_capacity(kube.clusters.len());
        for name in &kube.clusters {
            let cluster = clusters
                .iter()
                .find(|cluster| &cluster.target.name == name)
                .cloned()
                .ok_or_else(|| {
                    CoreError::Config(format!(
                        "host_groups: \"{}\": unknown Kubernetes cluster \"{name}\"",
                        group.name
                    ))
                })?;
            selected.push(cluster);
        }

        let targets = if kube.selector.is_some() {
            discover_targets(
                group,
                &selected,
                Duration::from_secs(group.per_host_timeout_secs),
                cancel,
            )
            .await?
        } else {
            selected
                .iter()
                .map(|cluster| {
                    FleetTarget::KubeCluster(KubeScopeRef {
                        cluster: cluster.target.name.clone(),
                        namespace: kube.namespace.clone(),
                    })
                })
                .collect()
        };
        Self::from_operation(FleetOperation::from_targets(group, &targets), selected)
    }

    /// Bind live cluster APIs to an existing frozen composition.
    ///
    /// Session restore uses this instead of discovery: saved pod and cluster
    /// identities stay unchanged, and no new pod can join the restored fleet.
    pub fn from_operation(fleet: FleetOperation, clusters: Vec<KubeFleetCluster>) -> Result<Self> {
        let clusters: BTreeMap<String, KubeFleetCluster> = clusters
            .into_iter()
            .map(|cluster| (cluster.target.name.clone(), cluster))
            .collect();
        for member in fleet.members() {
            let cluster = match member.target() {
                FleetTarget::KubePod(pod) => &pod.cluster,
                FleetTarget::KubeCluster(scope) => &scope.cluster,
                FleetTarget::Ssh(_) | FleetTarget::Net(_) => {
                    return Err(CoreError::Other(
                        "SSH or network member found in a Kubernetes fleet".into(),
                    ));
                }
            };
            if !clusters.contains_key(cluster) {
                return Err(CoreError::Config(format!(
                    "no configured Kubernetes cluster API for fleet member {cluster}"
                )));
            }
        }
        Ok(Self { fleet, clusters })
    }

    /// The composition frozen at fleet entry.
    pub fn fleet(&self) -> &FleetOperation {
        &self.fleet
    }

    /// Scoped member labels shown in the single fleet-wide confirmation.
    pub fn radius(&self) -> Vec<String> {
        self.fleet
            .members()
            .iter()
            .map(|member| member.name())
            .collect()
    }

    /// Human-readable radius for confirmation dialogs and audit output.
    pub fn confirmation_radius(&self) -> String {
        radius_line(&self.radius())
    }

    /// Validate a call for every member and require exactly one confirmation.
    ///
    /// There is intentionally no confirmation-mode argument: a fleet always
    /// asks once, including modes where a single cluster tab may auto-approve.
    pub fn gate(&self, call: &KubeToolCall) -> FleetGate {
        for member in self.fleet.members() {
            if let Err(error) = bind_fleet_call(call, member.target()) {
                return FleetGate::Refuse(format!("Error: {error}"));
            }
        }
        FleetGate::Ask(ApprovalScope::Once)
    }

    /// Record explicit user approval for one typed call over the full radius.
    ///
    /// UI callers invoke this only after the confirmation is accepted. The
    /// resulting capability is consumed by exactly one [`run`](Self::run).
    pub fn approve(&self, call: &KubeToolCall) -> Result<KubeFleetApproval> {
        match self.gate(call) {
            FleetGate::Ask(ApprovalScope::Once) => Ok(KubeFleetApproval {
                fleet: self.fleet.id(),
                call: call.clone(),
            }),
            FleetGate::Ask(ApprovalScope::PerHost) => Err(CoreError::Other(
                "Kubernetes fleets require one fleet-wide approval".into(),
            )),
            FleetGate::Refuse(reason) => Err(CoreError::Other(reason)),
        }
    }

    /// Run one explicitly approved typed call over the frozen composition.
    pub async fn run(
        &self,
        call: &KubeToolCall,
        approval: KubeFleetApproval,
    ) -> Result<KubeFleetReport> {
        self.run_until(call, approval, &CancellationToken::new())
            .await
    }

    /// [`run`](Self::run) with local cancellation of queued and running reads.
    pub async fn run_until(
        &self,
        call: &KubeToolCall,
        approval: KubeFleetApproval,
        cancel: &CancellationToken,
    ) -> Result<KubeFleetReport> {
        if approval.fleet != self.fleet.id() || &approval.call != call {
            return Err(CoreError::Other(
                "Kubernetes fleet approval does not match this fleet and call".into(),
            ));
        }
        let mut op = self.fleet.reopen();
        // Reject an inapplicable call before any cluster is contacted.
        for member in op.members() {
            bind_fleet_call(call, member.target())?;
        }

        let mut tasks = Vec::with_capacity(op.len());
        for (handle, member) in op.handles().zip(op.members()) {
            let target = member.target().clone();
            let cluster_name = match &target {
                FleetTarget::KubePod(pod) => &pod.cluster,
                FleetTarget::KubeCluster(scope) => &scope.cluster,
                FleetTarget::Ssh(_) | FleetTarget::Net(_) => {
                    return Err(CoreError::Other(
                        "SSH or network member found in a Kubernetes fleet".into(),
                    ));
                }
            };
            let cluster = self.clusters.get(cluster_name).cloned().ok_or_else(|| {
                CoreError::Other(format!("no API for Kubernetes cluster {cluster_name}"))
            })?;
            tasks.push((handle, KubeTask { target, cluster }));
        }

        let deadline = op.per_host_timeout();
        let limit = op.max_parallel().max(1) as usize;
        let handles: Vec<_> = tasks.iter().map(|(handle, _)| *handle).collect();
        let mut queue = tasks.into_iter().enumerate();
        let mut in_flight = FuturesUnordered::new();
        let mut finished = Vec::with_capacity(handles.len());

        loop {
            while in_flight.len() < limit && !cancel.is_cancelled() {
                match queue.next() {
                    Some((index, (_, task))) => {
                        op.set_progress(handles[index], filar_core::HostProgress::Running);
                        in_flight.push(run_one(
                            index,
                            task,
                            call.clone(),
                            deadline,
                            cancel.clone(),
                        ));
                    }
                    None => break,
                }
            }
            match in_flight.next().await {
                Some((index, run)) => {
                    op.set_progress(handles[index], filar_core::HostProgress::Done);
                    finished.push((index, run));
                }
                None => break,
            }
        }
        for (index, _) in queue {
            op.set_progress(handles[index], filar_core::HostProgress::Done);
            finished.push((index, HostRun::Cancelled));
        }
        finished.sort_by_key(|(index, _)| *index);
        let runs = finished
            .into_iter()
            .map(|(index, run)| (handles[index], run))
            .collect();
        let run = FleetRunReport::from_runs(op.id(), runs);
        let mut result = OperationResult::build(&op, &run, &[])?;
        // Pod describe/get/top are compared as rows (#619); anything else
        // folds as before, by digest with short answers quoted. Either way
        // a member's failure carries filar's own reason, not API text.
        let members: Vec<FleetTarget> = op.members().iter().map(|m| m.target().clone()).collect();
        let (check, registry) = match crate::kube_fleet_fold::check_for(call, &members) {
            Some(check) => (check, crate::kube_fleet_fold::registry()),
            None => (
                FleetCheck::ad_hoc(call.tool_name()).map_err(CoreError::Other)?,
                PreprocessorRegistry::new(),
            ),
        };
        let folded = fold_uniform(
            &check,
            &run,
            &mut result,
            &registry,
            &crate::kube_fleet_fold::error_reason,
        )?;
        let (new_pods, notices) = self.discover_changes(&op, cancel).await;
        Ok(KubeFleetReport {
            operation: op.id(),
            source: self.fleet.id(),
            fleet: op,
            result,
            run,
            folded,
            new_pods,
            notices,
        })
    }

    async fn discover_changes(
        &self,
        op: &FleetOperation,
        cancel: &CancellationToken,
    ) -> (Vec<String>, Vec<String>) {
        if cancel.is_cancelled()
            || op
                .group()
                .kube
                .as_ref()
                .and_then(|kube| kube.selector.as_ref())
                .is_none()
        {
            return (Vec::new(), Vec::new());
        }
        let clusters: Vec<_> = op
            .group()
            .kube
            .as_ref()
            .map(|kube| {
                kube.clusters
                    .iter()
                    .filter_map(|name| self.clusters.get(name).cloned())
                    .collect()
            })
            .unwrap_or_default();
        let existing: BTreeSet<String> = op
            .members()
            .iter()
            .filter_map(|member| match member.target() {
                FleetTarget::KubePod(pod) => Some(pod_identity(pod)),
                _ => None,
            })
            .collect();
        match discover_targets(op.group(), &clusters, op.per_host_timeout(), cancel).await {
            Ok(current) => {
                let mut new_pods: Vec<_> = current
                    .into_iter()
                    .filter_map(|target| match target {
                        FleetTarget::KubePod(pod) if !existing.contains(&pod_identity(&pod)) => {
                            Some(FleetTarget::KubePod(pod).name())
                        }
                        _ => None,
                    })
                    .collect();
                new_pods.sort();
                (new_pods, Vec::new())
            }
            Err(_) if cancel.is_cancelled() => (Vec::new(), Vec::new()),
            Err(error) => (
                Vec::new(),
                vec![format!("не удалось проверить новые поды: {error}")],
            ),
        }
    }
}

struct KubeTask {
    target: FleetTarget,
    cluster: KubeFleetCluster,
}

async fn run_one(
    index: usize,
    task: KubeTask,
    call: KubeToolCall,
    deadline: Duration,
    cancel: CancellationToken,
) -> (usize, HostRun) {
    let execute = async {
        let executor = KubeToolExecutor::new(
            Arc::clone(&task.cluster.api),
            task.cluster.target.clone(),
            Arc::clone(&task.cluster.secrets),
        );
        executor.execute_for_fleet(&call, &task.target).await
    };
    let run = tokio::select! {
        biased;
        _ = cancel.cancelled() => HostRun::Cancelled,
        result = async {
            match tokio::time::timeout(deadline, execute).await {
                Err(_) => HostRun::TimedOut(deadline),
                Ok(Ok(answer)) => HostRun::AnsweredText(answer.content),
                Ok(Err(error)) => HostRun::Failed(classify_error(error, &task.target)),
            }
        } => result,
    };
    (index, run)
}

fn classify_error(error: CoreError, target: &FleetTarget) -> CoreError {
    match error {
        CoreError::NotFound(message) if !matches!(target, FleetTarget::KubePod(_)) => {
            CoreError::Other(message)
        }
        other => other,
    }
}

async fn discover_targets(
    group: &HostGroup,
    clusters: &[KubeFleetCluster],
    deadline: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<FleetTarget>> {
    let kube = group.kube.as_ref().ok_or_else(|| {
        CoreError::Config(format!(
            "host group {} has no Kubernetes selection",
            group.name
        ))
    })?;
    let namespace = kube.namespace.clone();
    let selector = kube.selector.clone();
    let limit = group.max_parallel.max(1) as usize;
    let discovered: Vec<Result<(String, Vec<PodInfo>)>> = stream::iter(clusters.iter().cloned().map(|cluster| {
        let namespace = namespace.clone();
        let selector = selector.clone();
        let cancel = cancel.clone();
        async move {
            let name = cluster.target.name.clone();
            let request = async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(CoreError::Other(format!(
                        "Kubernetes fleet discovery for {name} was cancelled"
                    ))),
                    result = cluster.api.list_pods(Some(&namespace), selector.as_deref(), None) => result,
                }
            };
            let pods = match tokio::time::timeout(deadline, request).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(CoreError::Unavailable(format!(
                        "Kubernetes fleet discovery for {name} timed out after {}s",
                        deadline.as_secs()
                    )))
                }
            };
            Ok((name, pods))
        }
    }))
    .buffered(limit)
    .collect()
    .await;

    let mut targets = Vec::new();
    for discovery in discovered {
        let (cluster, mut pods) = discovery?;
        pods.retain(|pod| pod.ready);
        pods.sort_by(|left, right| {
            (&left.namespace, &left.name).cmp(&(&right.namespace, &right.name))
        });
        for pod in pods {
            let container = pod
                .containers
                .first()
                .map(|container| container.name.clone())
                .ok_or_else(|| {
                    CoreError::Other(format!(
                        "ready pod {cluster}/{}/{} has no regular container",
                        pod.namespace, pod.name
                    ))
                })?;
            targets.push(FleetTarget::KubePod(KubePodRef {
                cluster: cluster.clone(),
                namespace: pod.namespace,
                pod: pod.name,
                container,
            }));
        }
    }
    Ok(targets)
}

fn pod_identity(pod: &KubePodRef) -> String {
    format!("{}/{}/{}", pod.cluster, pod.namespace, pod.pod)
}

/// One completed Kubernetes fleet operation and its model-safe fold.
pub struct KubeFleetReport {
    operation: OperationId,
    /// The frozen composition the run was reopened from (#698 review).
    source: OperationId,
    fleet: FleetOperation,
    result: OperationResult,
    run: FleetRunReport,
    folded: FoldedTable,
    new_pods: Vec<String>,
    notices: Vec<String>,
}

impl KubeFleetReport {
    /// The fresh operation ID used for this call.
    pub fn operation(&self) -> OperationId {
        self.operation
    }

    /// Typed outcome of every frozen member.
    pub fn result(&self) -> &OperationResult {
        &self.result
    }

    /// Redacted member answers and transport outcomes, for UI observers only.
    pub fn run(&self) -> &FleetRunReport {
        &self.run
    }

    /// The existing fleet difference table.
    pub fn folded(&self) -> &FoldedTable {
        &self.folded
    }

    /// Ready pods discovered after the operation but absent from its snapshot.
    pub fn new_pods(&self) -> &[String] {
        &self.new_pods
    }

    /// Person-facing difference table, kept separate from the model result.
    pub fn view(&self, command: &str) -> FleetView {
        FleetView::build(
            &self.fleet,
            self.source,
            command,
            &self.run,
            &self.folded,
            &self.result.summary(),
        )
    }

    /// Final answered-member count for the frontend status bar.
    pub fn status(&self) -> FleetStatus {
        FleetStatus {
            operation: self.operation,
            answering: self.result.summary().answered(),
            total: self.fleet.len(),
            running: false,
            canary: false,
        }
    }

    /// Render only the summary, fold and composition notices for the model.
    pub fn render(&self) -> String {
        let mut output = self.result.summary().headline();
        output.push('\n');
        output.push_str(&self.folded.render());
        for notice in &self.notices {
            output.push_str(notice);
            output.push('\n');
        }
        if !self.new_pods.is_empty() {
            output.push_str(&format!(
                "появились поды, не вошедшие во флот: {}\n",
                self.new_pods.join(", ")
            ));
        }
        output
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use filar_core::{KubeGroup, StaticSecretProvider};
    use filar_transport::{
        ConfigMapInfo, ContainerInfo, EndpointInfo, EventInfo, IngressInfo, NamespaceInfo,
        NodeInfo, PodLogs, ResourceMetrics, RolloutRevision, ServiceInfo, WorkloadInfo,
        WorkloadKind,
    };

    use crate::fleet_result::HostState;
    use crate::kube_tools::{KubeResourceKind, KubeTopResource};

    use super::*;

    #[derive(Clone, Copy, Default)]
    enum Behaviour {
        #[default]
        Answer,
        Denied,
        Gone,
        Unavailable,
        Hang,
    }

    #[derive(Default)]
    pub(crate) struct MockCluster {
        pods: Mutex<Vec<PodInfo>>,
        behaviour: Mutex<BTreeMap<String, Behaviour>>,
        logs: Mutex<BTreeMap<String, PodLogs>>,
        delay: Mutex<Duration>,
        active: AtomicUsize,
        max_active: AtomicUsize,
        log_calls: Mutex<Vec<(String, String, Option<String>, bool)>>,
        pod_lists: AtomicUsize,
        /// `top_pods` answers like a cluster without metrics-server.
        no_metrics: std::sync::atomic::AtomicBool,
        /// `list_events` answers 404, like an API without `events` (#645).
        no_events: std::sync::atomic::AtomicBool,
        /// Secret metadata of this cluster (#646).
        secrets: Mutex<Vec<filar_transport::SecretInfo>>,
    }

    struct Active<'a>(&'a AtomicUsize);

    impl Drop for Active<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl MockCluster {
        fn enter(&self) -> Active<'_> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            Active(&self.active)
        }
    }

    #[async_trait]
    impl ClusterApi for MockCluster {
        async fn list_pods(
            &self,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<Vec<PodInfo>> {
            self.pod_lists.fetch_add(1, Ordering::SeqCst);
            let delay = *self.delay.lock().unwrap_or_else(|p| p.into_inner());
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(self.pods.lock().unwrap_or_else(|p| p.into_inner()).clone())
        }

        async fn get_pod(&self, _: &str, name: &str) -> Result<PodInfo> {
            let _active = self.enter();
            let delay = *self.delay.lock().unwrap_or_else(|p| p.into_inner());
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let behaviour = self
                .behaviour
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(name)
                .copied()
                .unwrap_or_default();
            match behaviour {
                Behaviour::Answer => self
                    .pods
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .find(|pod| pod.name == name)
                    .cloned()
                    .ok_or_else(|| CoreError::NotFound(format!("pod {name} disappeared"))),
                Behaviour::Denied => Err(CoreError::AccessDenied("RBAC denied".into())),
                Behaviour::Gone => Err(CoreError::NotFound("pod disappeared".into())),
                Behaviour::Unavailable => Err(CoreError::Unavailable("API unavailable".into())),
                Behaviour::Hang => {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    Err(CoreError::Unavailable("request timed out".into()))
                }
            }
        }

        async fn list_events(&self, _: Option<&str>, _: Option<&str>) -> Result<Vec<EventInfo>> {
            if self.no_events.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::NotFound("events: 404 page not found".into()));
            }
            Ok(Vec::new())
        }

        async fn pod_logs(
            &self,
            namespace: &str,
            pod: &str,
            container: Option<&str>,
            previous: bool,
            _: Option<Duration>,
            _: u32,
            _: usize,
        ) -> Result<PodLogs> {
            self.log_calls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((
                    namespace.into(),
                    pod.into(),
                    container.map(str::to_owned),
                    previous,
                ));
            Ok(self
                .logs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(pod)
                .cloned()
                .unwrap_or(PodLogs {
                    text: "ok".into(),
                    truncated: false,
                }))
        }

        async fn list_workloads(
            &self,
            _: Option<&str>,
            _: WorkloadKind,
        ) -> Result<Vec<WorkloadInfo>> {
            Ok(Vec::new())
        }

        async fn rollout_history(&self, _: &str, _: &str) -> Result<Vec<RolloutRevision>> {
            Ok(Vec::new())
        }

        async fn list_nodes(&self) -> Result<Vec<NodeInfo>> {
            Ok(Vec::new())
        }

        async fn top_pods(&self, _: Option<&str>) -> Result<Vec<ResourceMetrics>> {
            if self.no_metrics.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::Other(
                    "Unsupported: metrics.k8s.io is not available for pods (context ctx)".into(),
                ));
            }
            Ok(Vec::new())
        }

        async fn top_nodes(&self) -> Result<Vec<ResourceMetrics>> {
            Ok(Vec::new())
        }

        async fn list_services(&self, _: Option<&str>) -> Result<Vec<ServiceInfo>> {
            Ok(Vec::new())
        }

        async fn list_endpoints(&self, _: Option<&str>) -> Result<Vec<EndpointInfo>> {
            Ok(Vec::new())
        }

        async fn list_ingresses(&self, _: Option<&str>) -> Result<Vec<IngressInfo>> {
            Ok(Vec::new())
        }

        async fn list_configmaps(&self, _: Option<&str>) -> Result<Vec<ConfigMapInfo>> {
            Ok(Vec::new())
        }

        async fn list_secrets(
            &self,
            _: Option<&str>,
        ) -> Result<Vec<filar_transport::SecretInfo>> {
            Ok(self.secrets.lock().unwrap_or_else(|p| p.into_inner()).clone())
        }

        async fn namespaces(&self) -> Result<Vec<NamespaceInfo>> {
            Ok(Vec::new())
        }
    }

    pub(crate) fn pod(name: &str) -> PodInfo {
        PodInfo {
            namespace: "shop".into(),
            name: name.into(),
            phase: "Running".into(),
            ready: true,
            ready_containers: 1,
            container_count: 1,
            restarts: 0,
            last_termination: None,
            node: None,
            age_seconds: None,
            containers: vec![ContainerInfo {
                name: "main".into(),
                image: "example/web:1".into(),
                resource_requests: BTreeMap::new(),
                resource_limits: BTreeMap::new(),
                ports: Vec::new(),
            }],
        }
    }

    pub(crate) fn cluster(name: &str, pods: Vec<PodInfo>) -> (KubeFleetCluster, Arc<MockCluster>) {
        let mock = Arc::new(MockCluster {
            pods: Mutex::new(pods),
            ..MockCluster::default()
        });
        let target = KubeCluster {
            name: name.into(),
            context: format!("{name}-context"),
            ..KubeCluster::default()
        };
        let secrets = Arc::new(StaticSecretProvider::new());
        (KubeFleetCluster::new(target, mock.clone(), secrets), mock)
    }

    pub(crate) fn group(clusters: &[&str], selector: Option<&str>) -> HostGroup {
        HostGroup {
            name: "web-prod".into(),
            kube: Some(KubeGroup {
                clusters: clusters.iter().map(|name| (*name).into()).collect(),
                namespace: "shop".into(),
                selector: selector.map(str::to_owned),
            }),
            max_parallel: 2,
            per_host_timeout_secs: 30,
            ..HostGroup::default()
        }
    }

    fn describe() -> KubeToolCall {
        KubeToolCall::Describe {
            kind: KubeResourceKind::Pod,
            namespace: None,
            name: "ignored".into(),
            event_limit: 20,
        }
    }

    fn logs() -> KubeToolCall {
        KubeToolCall::Logs {
            namespace: "other".into(),
            pod: "ignored".into(),
            container: Some("other".into()),
            previous: true,
            since: None,
            tail: 100,
            limit_bytes: 4096,
        }
    }

    async fn run_approved(fleet: &KubeFleet, call: &KubeToolCall) -> KubeFleetReport {
        let approval = fleet.approve(call).expect("call is approved");
        fleet
            .run(call, approval)
            .await
            .expect("operation completes")
    }

    #[tokio::test]
    async fn composition_freezes_ready_pods_across_clusters_or_cluster_scopes() {
        let (eu, _) = cluster(
            "prod-eu",
            vec![pod("web-b"), pod("web-a"), {
                let mut pending = pod("pending");
                pending.ready = false;
                pending
            }],
        );
        let (us, _) = cluster("prod-us", vec![pod("web-c")]);
        let fleet = KubeFleet::open(
            &group(&["prod-eu", "prod-us"], Some("app=web")),
            vec![eu.clone(), us.clone()],
        )
        .await
        .expect("pod fleet opens");
        assert_eq!(
            fleet.radius(),
            [
                "prod-eu/shop/web-a/main",
                "prod-eu/shop/web-b/main",
                "prod-us/shop/web-c/main"
            ]
        );

        let scopes = KubeFleet::open(&group(&["prod-eu", "prod-us"], None), vec![eu, us])
            .await
            .expect("cluster fleet opens");
        assert_eq!(scopes.radius(), ["prod-eu/shop", "prod-us/shop"]);
    }

    #[tokio::test]
    async fn outcomes_keep_denial_disappearance_unavailability_and_timeout_distinct() {
        let (cluster, mock) = cluster(
            "prod-eu",
            vec![pod("ok"), pod("denied"), pod("gone"), pod("offline")],
        );
        *mock.behaviour.lock().unwrap_or_else(|p| p.into_inner()) = BTreeMap::from([
            ("denied".into(), Behaviour::Denied),
            ("gone".into(), Behaviour::Gone),
            ("offline".into(), Behaviour::Unavailable),
        ]);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        let report = run_approved(&fleet, &describe()).await;
        let states: Vec<_> = report
            .result()
            .rows()
            .iter()
            .map(|row| row.state())
            .collect();
        assert_eq!(
            states,
            [
                HostState::AccessDenied,
                HostState::PodDisappeared,
                HostState::NoContact,
                HostState::Success
            ]
        );
        let rendered = report.render();
        assert!(rendered.contains("access denied"), "{rendered}");
        assert!(rendered.contains("pod disappeared"), "{rendered}");

        let view = report.view("k8s_get pod");
        assert_eq!(view.groups.len(), 1);
        assert_eq!(view.groups[0].hosts, ["prod-eu/shop/ok/main"]);
        let dropped: Vec<_> = view
            .dropped
            .iter()
            .map(|row| (row.host.as_str(), row.state))
            .collect();
        assert_eq!(
            dropped,
            [
                ("prod-eu/shop/denied/main", HostState::AccessDenied),
                ("prod-eu/shop/gone/main", HostState::PodDisappeared),
                ("prod-eu/shop/offline/main", HostState::NoContact),
            ]
        );
        let status = report.status();
        assert_eq!(status.operation, report.operation());
        assert_eq!(status.answering, 3);
        assert_eq!(status.total, 4);
        assert!(!status.running);
    }

    #[tokio::test(start_paused = true)]
    async fn a_member_deadline_is_a_timeout_not_an_api_denial() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("slow")]);
        mock.behaviour
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert("slow".into(), Behaviour::Hang);
        let mut group = group(&["prod-eu"], Some("app=web"));
        group.per_host_timeout_secs = 1;
        let fleet = KubeFleet::open(&group, vec![cluster])
            .await
            .expect("fleet opens");
        let report = run_approved(&fleet, &describe()).await;
        assert_eq!(report.result().rows()[0].state(), HostState::TimedOut);
    }

    fn sized_pod(name: &str, image: &str, memory_limit: &str) -> PodInfo {
        let mut p = pod(name);
        p.restarts = 2;
        p.containers[0].image = image.into();
        p.containers[0].resource_requests =
            BTreeMap::from([("cpu".into(), "100m".into()), ("memory".into(), "64Mi".into())]);
        p.containers[0].resource_limits =
            BTreeMap::from([("cpu".into(), "500m".into()), ("memory".into(), memory_limit.into())]);
        p
    }

    fn describe_pod() -> KubeToolCall {
        KubeToolCall::Describe {
            kind: KubeResourceKind::Pod,
            namespace: Some("shop".into()),
            name: "ignored".into(),
            event_limit: 20,
        }
    }

    #[tokio::test]
    async fn pod_describe_is_compared_as_rows_with_requests_limits_and_image() {
        let (cluster, _) = cluster(
            "prod-eu",
            vec![
                sized_pod("a", "example/web:1", "128Mi"),
                sized_pod("b", "example/web:1", "128Mi"),
                sized_pod("c", "example/web:2", "256Mi"),
            ],
        );
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        let report = run_approved(&fleet, &describe_pod()).await;
        let text = report.render();
        assert!(text.contains("compared on: CONTAINER, IMAGE, CPU REQUEST"), "{text}");
        assert!(!text.contains("digest"), "no digests for a pod describe: {text}");
        assert!(text.contains("example/web:1") && text.contains("128Mi") && text.contains("100m"), "{text}");
        assert!(text.contains("example/web:2") || text.contains("256Mi"), "the odd pod shows its values: {text}");
        assert_eq!(report.folded().baseline().map(|group| group.len()), Some(2));
    }

    #[tokio::test]
    async fn pod_describe_without_events_compares_rows_not_pod_disappeared() {
        let (cluster, mock) = cluster(
            "prod-eu",
            vec![
                sized_pod("a", "example/web:1", "128Mi"),
                sized_pod("b", "example/web:1", "128Mi"),
                sized_pod("c", "example/web:2", "256Mi"),
                sized_pod("gone", "example/web:1", "128Mi"),
            ],
        );
        mock.no_events
            .store(true, std::sync::atomic::Ordering::SeqCst);
        mock.behaviour
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert("gone".into(), Behaviour::Gone);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        let report = run_approved(&fleet, &describe_pod()).await;
        let summary = report.result().summary();
        assert_eq!(
            summary.count(HostState::PodDisappeared),
            1,
            "only the pod that is really gone"
        );
        let text = report.render();
        assert!(
            text.contains("compared on: CONTAINER, IMAGE, CPU REQUEST"),
            "{text}"
        );
        assert!(
            text.contains("example/web:2") || text.contains("256Mi"),
            "{text}"
        );
        assert_eq!(report.folded().baseline().map(|group| group.len()), Some(2));
    }

    #[tokio::test]
    async fn a_fleet_compares_secret_metadata_and_sees_a_later_change() {
        let secret = |modified: &str| filar_transport::SecretInfo {
            namespace: "shop".into(),
            name: "db-creds".into(),
            type_: "Opaque".into(),
            keys: vec![filar_transport::SecretKeyInfo {
                name: "PASSWORD".into(),
                bytes: 24,
            }],
            age_seconds: None,
            created: Some("2026-11-01T10:00:00Z".into()),
            last_modified: Some(modified.into()),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            owners: vec![],
            immutable: false,
            tls: None,
        };
        let (eu, eu_mock) = cluster("prod-eu", vec![]);
        let (us, us_mock) = cluster("prod-us", vec![]);
        *eu_mock.secrets.lock().unwrap() = vec![secret("2026-11-01T10:00:00Z")];
        *us_mock.secrets.lock().unwrap() = vec![secret("2026-11-07T09:00:00Z")];
        let fleet = KubeFleet::open(&group(&["prod-eu", "prod-us"], None), vec![eu, us])
            .await
            .expect("fleet opens");
        let get = KubeToolCall::Get {
            kind: KubeResourceKind::Secret,
            namespace: Some("shop".into()),
            label_selector: None,
            field_selector: None,
            limit: 50,
        };
        let report = run_approved(&fleet, &get).await;
        let text = report.render();
        assert!(text.contains("differs"), "{text}");
        assert!(text.contains("2026-11-01T10:00:00Z") && text.contains("2026-11-07T09:00:00Z"), "the later change is visible: {text}");
        assert!(text.contains("PASSWORD (24 B)"), "keys, not values: {text}");
    }

    #[tokio::test]
    async fn pod_get_compares_state_not_names() {
        let (cluster, _) = cluster("prod-eu", vec![pod("a"), pod("b")]);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        let get = KubeToolCall::Get {
            kind: KubeResourceKind::Pod,
            namespace: None,
            label_selector: None,
            field_selector: None,
            limit: 50,
        };
        let report = run_approved(&fleet, &get).await;
        let text = report.render();
        assert!(text.contains("compared on: PHASE, READY, RESTARTS, LAST REASON, NODE"), "{text}");
        assert_eq!(report.folded().groups().len(), 1, "same state, one group: {text}");
    }

    #[tokio::test]
    async fn a_missing_metrics_api_is_one_named_reason_for_every_member() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a"), pod("b"), pod("c"), pod("d")]);
        mock.no_metrics.store(true, std::sync::atomic::Ordering::SeqCst);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        let top = KubeToolCall::Top {
            resource: crate::kube_tools::KubeTopResource::Pods,
            namespace: None,
            limit: 20,
        };
        let report = run_approved(&fleet, &top).await;
        let text = report.render();
        assert_eq!(
            text.matches("metrics-server is not installed").count(),
            1,
            "one line for all four: {text}"
        );
        assert!(text.contains("on 4 ("), "{text}");
        assert!(!text.contains("context ctx"), "no API text: {text}");
    }

    #[tokio::test]
    async fn pod_answers_use_the_existing_difference_fold() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a"), pod("b"), pod("c")]);
        *mock.logs.lock().unwrap_or_else(|p| p.into_inner()) = BTreeMap::from([
            (
                "a".into(),
                PodLogs {
                    text: "same".into(),
                    truncated: false,
                },
            ),
            (
                "b".into(),
                PodLogs {
                    text: "same".into(),
                    truncated: false,
                },
            ),
            (
                "c".into(),
                PodLogs {
                    text: "different".into(),
                    truncated: false,
                },
            ),
        ]);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        let report = run_approved(&fleet, &logs()).await;
        assert_eq!(report.folded().groups().len(), 2);
        assert_eq!(report.folded().baseline().map(|group| group.len()), Some(2));
        assert_eq!(report.result().summary().count(HostState::Divergent), 1);
        let calls = mock.log_calls.lock().unwrap_or_else(|p| p.into_inner());
        assert!(calls.iter().all(|(namespace, _, container, previous)| {
            namespace == "shop" && container.as_deref() == Some("main") && *previous
        }));
    }

    #[tokio::test]
    async fn new_pods_are_reported_without_joining_the_frozen_operation() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a"), pod("b")]);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        mock.pods
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(pod("new"));
        let report = run_approved(&fleet, &logs()).await;
        assert_eq!(report.result().rows().len(), 2);
        assert_eq!(report.new_pods(), ["prod-eu/shop/new/main"]);
        assert!(report
            .render()
            .contains("появились поды, не вошедшие во флот: prod-eu/shop/new/main"));
    }

    #[tokio::test]
    async fn gate_is_once_with_full_radius_and_rejects_unbound_calls() {
        let (cluster, _) = cluster("prod-eu", vec![pod("a"), pod("b")]);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        assert_eq!(fleet.gate(&logs()), FleetGate::Ask(ApprovalScope::Once));
        assert_eq!(ApprovalScope::Once.approvals_needed(fleet.fleet().len()), 1);
        assert_eq!(
            fleet.confirmation_radius(),
            "on 2 hosts: prod-eu/shop/a/main, prod-eu/shop/b/main"
        );
        let rollout = KubeToolCall::RolloutHistory {
            namespace: "shop".into(),
            deployment: "web".into(),
            limit: 20,
        };
        assert!(matches!(fleet.gate(&rollout), FleetGate::Refuse(_)));
        let nodes = KubeToolCall::Top {
            resource: KubeTopResource::Nodes,
            namespace: None,
            limit: 20,
        };
        assert!(matches!(fleet.gate(&nodes), FleetGate::Refuse(_)));
    }

    #[tokio::test]
    async fn fanout_never_exceeds_the_structural_parallel_limit() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a"), pod("b"), pod("c"), pod("d")]);
        *mock.delay.lock().unwrap_or_else(|p| p.into_inner()) = Duration::from_millis(30);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        run_approved(&fleet, &describe()).await;
        assert_eq!(mock.max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn approval_is_bound_to_one_fleet_and_one_exact_call() {
        let (first_cluster, first_mock) = cluster("prod-eu", vec![pod("a")]);
        let (second_cluster, _) = cluster("prod-us", vec![pod("b")]);
        let first = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![first_cluster])
            .await
            .expect("first fleet opens");
        let second = KubeFleet::open(&group(&["prod-us"], Some("app=web")), vec![second_cluster])
            .await
            .expect("second fleet opens");

        let approval = first.approve(&describe()).expect("call is approved");
        let error = match second.run(&describe(), approval).await {
            Err(error) => error,
            Ok(_) => panic!("another fleet's approval must not execute"),
        };
        assert!(error.to_string().contains("does not match"), "{error}");

        let approval = first.approve(&describe()).expect("call is approved");
        let error = match first.run(&logs(), approval).await {
            Err(error) => error,
            Ok(_) => panic!("approval must not cover a substituted call"),
        };
        assert!(error.to_string().contains("does not match"), "{error}");
        assert!(first_mock
            .log_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
    }

    #[tokio::test]
    async fn cancellation_skips_post_run_pod_discovery() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a")]);
        let fleet = KubeFleet::open(&group(&["prod-eu"], Some("app=web")), vec![cluster])
            .await
            .expect("fleet opens");
        assert_eq!(mock.pod_lists.load(Ordering::SeqCst), 1);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let call = describe();
        let approval = fleet.approve(&call).expect("call is approved");
        let report = fleet
            .run_until(&call, approval, &cancel)
            .await
            .expect("cancelled operation returns its partial result");
        assert_eq!(report.result().summary().cancelled(), 1);
        assert_eq!(
            mock.pod_lists.load(Ordering::SeqCst),
            1,
            "no rediscovery after cancellation"
        );
        assert!(report.new_pods().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn initial_discovery_has_a_per_cluster_deadline() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a")]);
        *mock.delay.lock().unwrap_or_else(|p| p.into_inner()) = Duration::from_secs(3600);
        let mut group = group(&["prod-eu"], Some("app=web"));
        group.per_host_timeout_secs = 1;
        let error = match KubeFleet::open(&group, vec![cluster]).await {
            Err(error) => error,
            Ok(_) => panic!("hung discovery must time out"),
        };
        assert!(
            matches!(&error, CoreError::Unavailable(message) if message.contains("timed out after 1s")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn initial_discovery_honors_cancellation() {
        let (cluster, mock) = cluster("prod-eu", vec![pod("a")]);
        *mock.delay.lock().unwrap_or_else(|p| p.into_inner()) = Duration::from_secs(3600);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = match KubeFleet::open_until(
            &group(&["prod-eu"], Some("app=web")),
            vec![cluster],
            &cancel,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("cancelled discovery must not open a fleet"),
        };
        assert!(error.to_string().contains("cancelled"), "{error}");
    }
}
