//! Kubernetes agent loop for cluster tabs (#575).
//!
//! The loop executes only typed [`KubeToolCall`] reads and, in a cluster tab
//! with a writer (#639), typed [`crate::KubeWriteCall`] writes behind their
//! own gate: dry run, diff, confirmation in every mode. It never adapts
//! Kubernetes operations to shell commands or `CommandExecutor`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use filar_core::{CommandConfirmMode, CoreError, KubeCluster, Result, TagPolicy};
use filar_transport::ClusterWriteApi;
use tokio_util::sync::CancellationToken;

use crate::arbiter::{self, ArbiterContext, AuditResult, KubernetesArbiterTarget, ARBITER_TIMEOUT_SECS, HISTORY_TAIL_EXCHANGES};
use crate::fleet_gate::{ApprovalScope, FleetGate};
use crate::fleet_view::{FleetStatus, FleetView};
use crate::length_recovery;
use crate::risk::{PendingScores, RiskInput, RiskScorer};
use crate::{
    build_kube_system_prompt, kube_call_confirmation_decision, kube_tool_definitions,
    kube_tools::build_kube_fleet_system_prompt, parse_kube_tool_call, AgentEvent, ChatMessage,
    ChatRequest, CommandConfirmer, ConfirmDecision, EventSink, KubeFleet, KubeToolExecutor,
    LlmClient, ToolCall,
};

const MAX_ITERATIONS: usize = 50;
const MAX_MISSING_EXPLANATION_RETRIES: u32 = 2;
/// The confirmation line for a `pod_http_get` outside the diagnostic paths
/// (#643).
const APPLICATION_STATE_WARNING: &str =
    "Path is not on the diagnostic list: the application may change its state.";

/// The agent's confirmer with the arbiter in front of it (#620): the audit
/// runs, its verdict is emitted, then the user is asked. Wrapping the
/// confirmer reaches the log-source paths too, which confirm on their own.
struct AuditedConfirmer<'a> {
    agent: &'a KubeAgent,
    /// This run's conversation up to the call: the arbiter's recent context.
    /// Passed down rather than kept on the agent, whose `run` takes `&self`
    /// and may serve two turns at once.
    conversation: &'a [ChatMessage],
    /// The audit arrives before the user's answer and survives until it (#757).
    state: Mutex<ConfirmationAudit>,
}

#[derive(Default)]
struct ConfirmationAudit {
    result: Option<AuditResult>,
    approved: Option<bool>,
}

impl AuditedConfirmer<'_> {
    fn denial_message(&self, base: &str) -> String {
        let state = self.state.lock().unwrap();
        if state.approved == Some(false) {
            arbiter::denial_message(base, state.result.as_ref())
        } else {
            base.to_string()
        }
    }

    fn enrich_reply(&self, mut reply: ChatMessage) -> ChatMessage {
        reply.content = self.denial_message(&reply.content);
        reply
    }
}

#[async_trait::async_trait]
impl CommandConfirmer for AuditedConfirmer<'_> {
    async fn confirm(&self, command: &str, explanation: &str, destructive: bool) -> Result<bool> {
        let audit = self
            .agent
            .audit(command, explanation, destructive, self.conversation)
            .await;
        self.state.lock().unwrap().result = audit;
        // A turn cancelled while the arbiter was busy asks nobody.
        if self.agent.cancelled() {
            return Err(CoreError::Other("cancelled".into()));
        }
        let approved = self
            .agent
            .confirmer
            .confirm(command, explanation, destructive)
            .await?;
        self.state.lock().unwrap().approved = Some(approved);
        Ok(approved)
    }
}

/// Receives the person-facing view and final status of a fleet operation.
pub type KubeFleetObserver = Arc<dyn Fn(FleetView, FleetStatus) + Send + Sync>;

enum KubeExecution {
    Cluster {
        executor: KubeToolExecutor,
        target: KubeCluster,
        namespace: Option<String>,
    },
    Fleet {
        fleet: Arc<KubeFleet>,
        observer: Option<KubeFleetObserver>,
    },
}

/// LLM ↔ read-only Kubernetes API orchestration for a cluster or frozen fleet.
pub struct KubeAgent {
    llm: Arc<dyn LlmClient>,
    execution: KubeExecution,
    confirmer: Arc<dyn CommandConfirmer>,
    confirm_mode: CommandConfirmMode,
    tag_policies: Vec<TagPolicy>,
    event_sink: Option<EventSink>,
    cancellation: Option<CancellationToken>,
    /// Log sources for `query_logs` (#579); cluster tabs only.
    log_sources: Option<Arc<crate::logs::LogSources>>,
    /// Independent command arbiter (#620), as in [`crate::Agent`].
    arbiter: Option<KubeArbiter>,
    /// Command safety scorer (#549, #631); cluster tabs only. Advisory.
    risk_scorer: Option<Arc<dyn RiskScorer>>,
    /// Write access (#639); cluster tabs only. `None` = read-only tab.
    writer: Option<Arc<dyn ClusterWriteApi>>,
    /// How long a scale, restart or undo waits for its rollout (#641).
    rollout_wait: Duration,
}

/// The arbiter of a [`KubeAgent`] (#620).
struct KubeArbiter {
    llm: Arc<dyn LlmClient>,
    /// Arbiter profile name, for `CommandAudited` (see `Agent`).
    model_name: String,
}

impl KubeAgent {
    /// Create a cluster agent for the selected target and default namespace.
    pub fn new(
        llm: Arc<dyn LlmClient>,
        executor: KubeToolExecutor,
        target: KubeCluster,
        namespace: Option<String>,
        confirmer: Arc<dyn CommandConfirmer>,
        confirm_mode: CommandConfirmMode,
        tag_policies: Vec<TagPolicy>,
    ) -> Self {
        Self {
            llm,
            execution: KubeExecution::Cluster {
                executor,
                target,
                namespace,
            },
            confirmer,
            confirm_mode,
            tag_policies,
            event_sink: None,
            cancellation: None,
            log_sources: None,
            arbiter: None,
            risk_scorer: None,
            writer: None,
            rollout_wait: crate::kube_write::ROLLOUT_WAIT,
        }
    }

    /// Create an agent whose every approved typed call covers one frozen fleet.
    pub fn new_fleet(
        llm: Arc<dyn LlmClient>,
        fleet: Arc<KubeFleet>,
        confirmer: Arc<dyn CommandConfirmer>,
        confirm_mode: CommandConfirmMode,
        tag_policies: Vec<TagPolicy>,
    ) -> Self {
        Self {
            llm,
            execution: KubeExecution::Fleet {
                fleet,
                observer: None,
            },
            confirmer,
            confirm_mode,
            tag_policies,
            event_sink: None,
            cancellation: None,
            log_sources: None,
            arbiter: None,
            risk_scorer: None,
            writer: None,
            rollout_wait: crate::kube_write::ROLLOUT_WAIT,
        }
    }

    /// Send full per-member answers only to the frontend's fleet panel.
    pub fn fleet_observer(mut self, observer: KubeFleetObserver) -> Self {
        if let KubeExecution::Fleet { observer: slot, .. } = &mut self.execution {
            *slot = Some(observer);
        }
        self
    }

    /// Log sources (#579, #583): `query_logs` in a cluster tab, and
    /// `pod_logs_history` in a cluster tab and in a fleet (where it is one
    /// query for all pods, asked once). A fleet never gets `query_logs`.
    pub fn log_sources(mut self, sources: Option<Arc<crate::logs::LogSources>>) -> Self {
        self.log_sources = sources.filter(|s| !s.is_empty());
        self
    }

    fn cluster_log_sources(&self) -> Option<&Arc<crate::logs::LogSources>> {
        match self.execution {
            KubeExecution::Cluster { .. } => self.log_sources.as_ref(),
            KubeExecution::Fleet { .. } => None,
        }
    }

    /// Audit every request this agent asks the user to confirm with an
    /// independent model (#620): typed `k8s_*` calls, `query_logs`,
    /// `pod_logs_history`, in a cluster tab and in a fleet. The verdict is
    /// emitted as [`AgentEvent::CommandAudited`] before the confirmation; it
    /// never blocks or approves anything, and a failed audit is reported as
    /// unavailable. `None` or `enabled = false` turns it off.
    pub fn arbiter(
        mut self,
        llm: Option<Arc<dyn LlmClient>>,
        enabled: bool,
        model_name: impl Into<String>,
    ) -> Self {
        let model_name = model_name.into();
        self.arbiter = llm
            .filter(|_| enabled)
            .map(|llm| KubeArbiter { llm, model_name });
        self
    }

    /// Rate every request proposed in a cluster tab with a safety scorer
    /// (#631), as [`crate::Agent`] does for shell commands (#549): typed
    /// `k8s_*` calls, `query_logs` and `pod_logs_history`, in every
    /// confirmation mode. The rating runs in its own task — neither the
    /// confirmation nor the request waits for it — and arrives as
    /// [`AgentEvent::CommandScored`] with the proposal's id; an error or a
    /// timeout is reported as unavailable. A fleet is never rated, like an
    /// SSH fleet. `None` turns it off.
    pub fn risk_scorer(mut self, scorer: Option<Arc<dyn RiskScorer>>) -> Self {
        self.risk_scorer = scorer;
        self
    }

    /// Start rating a proposed request, if a scorer is set and this is a
    /// cluster tab (#631). Fleets are not rated. `namespace` is the
    /// request's own namespace when it names one (`-n kube-system`); the
    /// tab's otherwise — as the confirmation dialog shows it.
    fn spawn_risk_score(
        &self,
        scores: &PendingScores,
        proposal_id: u64,
        command: &str,
        explanation: &str,
        namespace: Option<&str>,
    ) {
        let Some(scorer) = self.risk_scorer.clone() else {
            return;
        };
        let KubeExecution::Cluster {
            target,
            namespace: tab_namespace,
            ..
        } = &self.execution
        else {
            return;
        };
        let namespace = namespace.or(tab_namespace.as_deref());
        let input = RiskInput {
            command: command.to_string(),
            explanation: explanation.to_string(),
            target: arbiter::target_description(&ArbiterContext {
                is_local: false,
                ssh_info: None,
                kubernetes: Some(KubernetesArbiterTarget::new(target, namespace)),
                winrm: None,
                network: None,
                database: None,
            }),
        };
        scores.spawn(scorer, input, proposal_id, self.event_sink.clone());
    }

    /// Emit `event`; a proposal also starts its safety rating (#631), with
    /// `namespace` as in [`Self::spawn_risk_score`]. The log-source paths,
    /// which announce their own proposals, use it as their sink.
    fn emit_and_rate(&self, scores: &PendingScores, event: AgentEvent, namespace: Option<&str>) {
        if let AgentEvent::CommandProposed { proposal_id, .. } = &event {
            scores.note_proposal(*proposal_id);
        }
        let rates =
            self.risk_scorer.is_some() && matches!(self.execution, KubeExecution::Cluster { .. });
        // Copy the proposal only when it is going to be rated.
        let rate = match &event {
            AgentEvent::CommandProposed {
                proposal_id,
                command,
                explanation,
                ..
            } if rates => Some((*proposal_id, command.clone(), explanation.clone())),
            _ => None,
        };
        self.emit(event);
        if let Some((proposal_id, command, explanation)) = rate {
            self.spawn_risk_score(scores, proposal_id, &command, &explanation, namespace);
        }
    }

    /// Give a cluster tab write access (#639). Every write is dry-run on
    /// the server, shown with its diff and confirmed, in every mode. A fleet
    /// ignores it: write tools are never offered to fleets.
    pub fn cluster_writer(mut self, writer: Option<Arc<dyn ClusterWriteApi>>) -> Self {
        self.writer = writer;
        self
    }

    /// How long a scale, restart or undo waits for its rollout before the
    /// agent gets the status as it is (#641). Default [`crate::kube_write::ROLLOUT_WAIT`].
    pub fn rollout_wait(mut self, wait: Duration) -> Self {
        self.rollout_wait = wait;
        self
    }

    /// The writer, when this is a cluster tab that has one.
    fn cluster_writer_api(&self) -> Option<&Arc<dyn ClusterWriteApi>> {
        match self.execution {
            KubeExecution::Cluster { .. } => self.writer.as_ref(),
            KubeExecution::Fleet { .. } => None,
        }
    }

    /// The write tools offered in this tab: none in a fleet or without a
    /// writer.
    fn write_tools(&self) -> Vec<crate::ToolDef> {
        if self.cluster_writer_api().is_some() {
            crate::kube_write::kube_write_tool_definitions(self.confirm_mode)
        } else {
            Vec::new()
        }
    }

    /// What the arbiter and the safety scorer are told about the target.
    fn arbiter_target(&self) -> String {
        match &self.execution {
            KubeExecution::Cluster {
                target, namespace, ..
            } => arbiter::target_description(&ArbiterContext {
                is_local: false,
                ssh_info: None,
                kubernetes: Some(KubernetesArbiterTarget::new(target, namespace.as_deref())),
                winrm: None,
                network: None,
                database: None,
            }),
            KubeExecution::Fleet { fleet, .. } => format!(
                "Kubernetes fleet {} (read-only API, one approval for every member; {})",
                fleet.fleet().group_name(),
                fleet.confirmation_radius()
            ),
        }
    }

    /// Run the arbiter on a request about to be shown for confirmation.
    async fn audit(
        &self,
        command: &str,
        explanation: &str,
        destructive: bool,
        conversation: &[ChatMessage],
    ) -> Option<AuditResult> {
        // Called only when a window opens — a write, or a request a tag
        // policy tightened — so `never` mode is no reason to skip it.
        let Some(audit_by) = &self.arbiter else {
            return None;
        };
        let history_tail =
            arbiter::history_tail_from_messages(conversation, HISTORY_TAIL_EXCHANGES);
        let messages = arbiter::build_audit_messages(
            command,
            explanation,
            destructive,
            &self.arbiter_target(),
            &history_tail,
            "kubernetes",
        );
        let audit = arbiter::run_audit(
            audit_by.llm.as_ref(),
            messages,
            Duration::from_secs(ARBITER_TIMEOUT_SECS),
            self.cancellation.as_ref(),
        )
        .await;
        self.emit(AgentEvent::CommandAudited {
            verdict: audit.verdict.label().to_string(),
            reason: audit.reason.clone(),
            arbiter_model: Some(audit_by.model_name.clone()),
            unavailable: audit.unavailable,
        });
        if audit.tokens_in > 0 || audit.tokens_out > 0 {
            self.emit(AgentEvent::TokenUsage {
                tokens_in: audit.tokens_in,
                tokens_out: audit.tokens_out,
                cost: audit.cost,
                model: audit.model.clone(),
                arbiter: true,
            });
        }
        Some(audit)
    }

    /// Deliver progress and tool events to a frontend.
    pub fn event_sink(mut self, sink: EventSink) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// Allow Ctrl+Z to cancel model, confirmation and API waits.
    pub fn cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    fn emit(&self, event: AgentEvent) {
        if let Some(sink) = &self.event_sink {
            sink(event);
        }
    }

    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    async fn cancellable<F, T>(&self, future: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        if let Some(token) = &self.cancellation {
            tokio::select! {
                _ = token.cancelled() => Err(CoreError::Other("cancelled".into())),
                result = future => result,
            }
        } else {
            future.await
        }
    }

    /// Run one user turn, including any approved Kubernetes API calls.
    pub async fn run(&self, user_prompt: &str, history: &[ChatMessage]) -> Result<String> {
        self.emit(AgentEvent::Started);
        // The ratings and the last-proposal id belong to this turn (#644,
        // #698): a dropped `run` future aborts them with it, and another
        // turn of the same agent never touches them.
        let scores = PendingScores::default();
        let result = self.run_loop(user_prompt, history, &scores).await;
        // Ratings in flight land before the terminal event; a cancel drops
        // them, so none follows `Cancelled` or reaches a closed tab.
        scores.settle(self.cancellation.as_ref()).await;
        match result {
            // A cancel that lands while ratings settle ends the turn as
            // cancelled for the frontend — a late `Finished` would clear the
            // state of a request started since — while the caller still
            // gets the answer.
            Ok(text) if self.cancelled() => {
                self.emit(AgentEvent::Cancelled {
                    proposal_id: scores.last_proposal(),
                });
                Ok(text)
            }
            Ok(text) => {
                self.emit(AgentEvent::Finished(text.clone()));
                Ok(text)
            }
            Err(error) => {
                if self.cancelled() || error.to_string() == "cancelled" {
                    self.emit(AgentEvent::Cancelled {
                        proposal_id: scores.last_proposal(),
                    });
                } else {
                    self.emit(AgentEvent::Error(error.to_string()));
                }
                Err(error)
            }
        }
    }

    async fn run_loop(
        &self,
        user_prompt: &str,
        history: &[ChatMessage],
        scores: &PendingScores,
    ) -> Result<String> {
        let prompt = match &self.execution {
            KubeExecution::Cluster {
                target, namespace, ..
            } => {
                let writes: Vec<String> =
                    self.write_tools().into_iter().map(|tool| tool.name).collect();
                if writes.is_empty() {
                    build_kube_system_prompt(target, namespace.as_deref())
                } else {
                    crate::kube_tools::build_kube_write_system_prompt(
                        target,
                        namespace.as_deref(),
                        &writes,
                    )
                }
            }
            KubeExecution::Fleet { fleet, .. } => build_kube_fleet_system_prompt(fleet.fleet()),
        };
        let mut prompt = prompt;
        if let Some(sources) = self.cluster_log_sources() {
            prompt.push_str(&sources.prompt_section());
        }
        if self.log_sources.is_some() {
            prompt.push('\n');
            prompt.push_str(crate::logs::k8s::POD_LOGS_HISTORY_PROMPT);
            prompt.push('\n');
        }
        let mut messages = vec![ChatMessage::system(prompt)];
        messages.extend_from_slice(history);
        messages.push(ChatMessage::user(user_prompt));
        let mut tools = kube_tool_definitions(self.confirm_mode);
        // A fleet fans calls out to its members; one pod's HTTP endpoint is
        // a cluster-tab tool (#578).
        if matches!(self.execution, KubeExecution::Fleet { .. }) {
            tools.retain(|tool| tool.name != crate::pod_http::TOOL_POD_HTTP_GET);
        }
        if let Some(sources) = self.cluster_log_sources() {
            tools.push(sources.tool_definition(self.confirm_mode));
        }
        if self.log_sources.is_some() {
            let fleet = matches!(self.execution, KubeExecution::Fleet { .. });
            tools.push(crate::logs::k8s::pod_logs_history_definition(self.confirm_mode, fleet));
        }
        tools.extend(self.write_tools());
        let mut missing_explanations = 0;
        // Calls proposed in this turn (#753): tool name + arguments without
        // the explanation.
        let mut proposed: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();

        for _ in 0..MAX_ITERATIONS {
            let request = ChatRequest {
                messages: messages.clone(),
                tools: tools.clone(),
            };
            let (response, spent) = length_recovery::with_spent_usage(async {
                if let Some(sink) = &self.event_sink {
                    let sink = sink.clone();
                    let on_delta = move |delta: String| sink(AgentEvent::TextDelta(delta));
                    self.cancellable(self.llm.chat_stream(&request, &on_delta))
                        .await
                } else {
                    self.cancellable(self.llm.chat(&request)).await
                }
            })
            .await;
            self.emit_spent_usage(spent);
            let response = response?;

            if let Some(usage) = &response.usage {
                self.emit(AgentEvent::TokenUsage {
                    tokens_in: usage.prompt_tokens.unwrap_or(0),
                    tokens_out: usage.completion_tokens.unwrap_or(0),
                    cost: usage.cost,
                    model: response.model.clone(),
                    arbiter: false,
                });
            }

            if response.tool_calls.is_empty() {
                return Ok(response.text);
            }
            messages.push(ChatMessage::assistant_with_tools(
                &response.text,
                response.tool_calls.clone(),
            ));

            if self.confirm_mode == CommandConfirmMode::Explain {
                let errors = response
                    .tool_calls
                    .iter()
                    .filter_map(|call| {
                        explanation_error(call).map(|error| (call.id.clone(), error))
                    })
                    .collect::<Vec<_>>();
                if !errors.is_empty() {
                    missing_explanations += 1;
                    if missing_explanations > MAX_MISSING_EXPLANATION_RETRIES {
                        return Err(CoreError::Other(
                            "Agent repeatedly proposed Kubernetes calls without the required explanation. Stopping."
                                .into(),
                        ));
                    }
                    messages.extend(explanation_retry_messages(&response.tool_calls, &errors));
                    continue;
                }
                missing_explanations = 0;
            }

            // Once the agent is caught repeating itself (#753) the rest of
            // the batch is answered without running anything.
            let mut stop: Option<crate::LoopStop> = None;
            for call in &response.tool_calls {
                if stop.is_some() {
                    messages.push(ChatMessage::tool(
                        &call.id,
                        "Not executed: the agent is repeating itself; the turn is stopping.".to_string(),
                    ));
                    continue;
                }
                let reply = self.process_tool_call(call, &messages, scores).await?;
                messages.push(reply);
                let key = kube_repeat_key(call);
                let times = proposed.entry(key.clone()).or_insert(0);
                *times += 1;
                if *times >= crate::agent::LOOP_REPEAT_THRESHOLD {
                    // The full key counts; the line shows the redacted
                    // arguments, so a manifest never reaches the feed.
                    stop = Some(crate::LoopStop::Repeating {
                        command: crate::agent::display_command(&kube_repeat_display(call)),
                        times: *times,
                    });
                }
            }
            if let Some(stop) = stop {
                return self
                    .stop_with_summary(stop, &mut messages, crate::agent::NUDGE_REPEATING)
                    .await;
            }
        }

        let stop = crate::LoopStop::IterationLimit { max: MAX_ITERATIONS };
        self.stop_with_summary(stop, &mut messages, crate::agent::NUDGE_ITERATION_LIMIT)
            .await
    }

    /// Report the requests behind an answer that the output limit cut off
    /// (#813), before the usage of the last one.
    fn emit_spent_usage(&self, spent: Vec<crate::TokenUsage>) {
        for usage in spent {
            self.emit(AgentEvent::TokenUsage {
                tokens_in: usage.prompt_tokens.unwrap_or(0),
                tokens_out: usage.completion_tokens.unwrap_or(0),
                cost: usage.cost,
                model: None,
                arbiter: false,
            });
        }
    }

    /// End a turn the agent did not finish on its own (#753): the one-line
    /// [`AgentEvent::LoopStopped`], then one request with no tools whose
    /// text is the answer. A failed request still ends the turn (with the
    /// line alone); a cancellation stays a cancellation.
    async fn stop_with_summary(
        &self,
        stop: crate::LoopStop,
        messages: &mut Vec<ChatMessage>,
        nudge: &str,
    ) -> Result<String> {
        self.emit(AgentEvent::LoopStopped(stop));
        messages.push(ChatMessage::user(nudge));
        let request = ChatRequest {
            messages: messages.clone(),
            tools: Vec::new(),
        };
        let (response, spent) = length_recovery::with_spent_usage(async {
            if let Some(sink) = &self.event_sink {
                let sink = sink.clone();
                let on_delta = move |delta: String| sink(AgentEvent::TextDelta(delta));
                self.cancellable(self.llm.chat_stream(&request, &on_delta)).await
            } else {
                self.cancellable(self.llm.chat(&request)).await
            }
        })
        .await;
        self.emit_spent_usage(spent);
        match response {
            Ok(response) => {
                if let Some(usage) = &response.usage {
                    self.emit(AgentEvent::TokenUsage {
                        tokens_in: usage.prompt_tokens.unwrap_or(0),
                        tokens_out: usage.completion_tokens.unwrap_or(0),
                        cost: usage.cost,
                        model: response.model.clone(),
                        arbiter: false,
                    });
                }
                Ok(response.text)
            }
            Err(e)
                if self
                    .cancellation
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled()) =>
            {
                Err(e)
            }
            Err(e) => {
                tracing::warn!(error = %e, "summary after a stopped Kubernetes loop failed");
                Ok(String::new())
            }
        }
    }

    /// One model tool call: parse it, put it through the confirmation gate
    /// (with the application-state warning for `pod_http_get` outside the
    /// diagnostic paths, #643), run it and answer the model.
    async fn process_tool_call(
        &self,
        call: &ToolCall,
        conversation: &[ChatMessage],
        scores: &PendingScores,
    ) -> Result<ChatMessage> {
        // Every confirmation of this call — typed request or log query —
        // goes through the arbiter first (#620).
        let confirmer = AuditedConfirmer {
            agent: self,
            conversation,
            state: Mutex::new(ConfirmationAudit::default()),
        };
        if call.name == crate::logs::k8s::TOOL_POD_LOGS_HISTORY {
            let Some(sources) = &self.log_sources else {
                return Ok(ChatMessage::tool(&call.id, "Error: no log sources are configured."));
            };
            let emit = |event: AgentEvent| self.emit_and_rate(scores, event, None);
            let proposal_id = crate::agent::next_proposal_id();
            let reply = match &self.execution {
                KubeExecution::Cluster { target, namespace, .. } => {
                    // The cluster's own tag policies tighten the gate as for
                    // every other request of this tab.
                    let mode = filar_core::tag_policy_floor(self.confirm_mode, &self.tag_policies, &target.tags)
                        .unwrap_or(self.confirm_mode);
                    sources
                        .process_pod_logs_history(
                            call,
                            &target.name,
                            namespace.as_deref().or(target.default_namespace.as_deref()),
                            None,
                            mode,
                            &confirmer,
                            &emit,
                            self.cancellation.as_ref(),
                            proposal_id,
                        )
                        .await
                }
                KubeExecution::Fleet { fleet, .. } => {
                    let members = fleet_log_members(fleet.fleet());
                    sources
                        .process_fleet_pod_logs(
                            call,
                            &members,
                            &confirmer,
                            &emit,
                            self.cancellation.as_ref(),
                            proposal_id,
                        )
                        .await
                }
            }?;
            return Ok(confirmer.enrich_reply(reply));
        }
        if call.name == crate::logs::TOOL_QUERY_LOGS {
            let Some(sources) = self.cluster_log_sources() else {
                return Ok(ChatMessage::tool(
                    &call.id,
                    "Error: no log sources are available here.",
                ));
            };
            let emit = |event: AgentEvent| self.emit_and_rate(scores, event, None);
            return sources
                .process(
                    call,
                    self.confirm_mode,
                    &confirmer,
                    &emit,
                    self.cancellation.as_ref(),
                    crate::agent::next_proposal_id(),
                )
                .await
                .map(|reply| confirmer.enrich_reply(reply));
        }
        if crate::kube_write::is_kube_write_tool(&call.name) {
            return self.process_write_tool_call(call, &confirmer, scores).await;
        }
        let default_namespace = match &self.execution {
            KubeExecution::Cluster { namespace, .. } => namespace.as_deref(),
            KubeExecution::Fleet { fleet, .. } => fleet
                .fleet()
                .group()
                .kube
                .as_ref()
                .map(|kube| kube.namespace.as_str()),
        };
        let parsed = match parse_kube_tool_call(&call.name, &call.arguments, default_namespace) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Ok(ChatMessage::tool(
                    &call.id,
                    format!("Error: invalid Kubernetes tool call: {error}"),
                ));
            }
        };
        let display = parsed.display_command();
        let explanation = call
            .arguments
            .get("explanation")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Read-only Kubernetes API request")
            .to_string();
        // The mode the gate actually judges by: a tag policy can tighten
        // the tab's setting, and the proposal must report that effective
        // mode, not the raw one (#698 review).
        let effective_mode = match &self.execution {
            KubeExecution::Cluster { target, .. } => {
                filar_core::tag_policy_floor(self.confirm_mode, &self.tag_policies, &target.tags)
                    .unwrap_or(self.confirm_mode)
            }
            KubeExecution::Fleet { .. } => self.confirm_mode,
        };
        let (confirmation_explanation, decision) = match &self.execution {
            KubeExecution::Cluster {
                target, namespace, ..
            } => {
                let target_namespace = parsed.namespace().or(namespace.as_deref());
                // A path outside the diagnostic list is asked in every mode,
                // and the window says why (#643).
                let warning = if parsed.may_change_application_state() {
                    format!("\n{APPLICATION_STATE_WARNING}")
                } else {
                    String::new()
                };
                (
                    format!(
                        "{explanation}\n\n{}\nTarget: {} / {}{warning}",
                        parsed.confirmation_context(target),
                        target.name,
                        target_namespace.unwrap_or("all / cluster-scoped"),
                    ),
                    kube_call_confirmation_decision(
                        &parsed,
                        effective_mode,
                        target,
                        &self.tag_policies,
                    ),
                )
            }
            KubeExecution::Fleet { fleet, .. } => {
                let decision = match fleet.gate(&parsed) {
                    FleetGate::Ask(ApprovalScope::Once) => ConfirmDecision::NeedsConfirmation,
                    FleetGate::Ask(ApprovalScope::PerHost) => ConfirmDecision::Blocked(
                        "Kubernetes fleets require one fleet-wide approval".into(),
                    ),
                    FleetGate::Refuse(reason) => ConfirmDecision::Blocked(reason),
                };
                (
                    format!(
                        "{explanation}\n\nTool: {}\nArguments: {}\nFleet: {} / {}",
                        parsed.tool_name(),
                        parsed.arguments(),
                        fleet.fleet().group_name(),
                        default_namespace.unwrap_or("all / cluster-scoped"),
                    ),
                    decision,
                )
            }
        };

        let proposal_id = crate::agent::next_proposal_id();
        self.emit_and_rate(
            scores,
            AgentEvent::CommandProposed {
                proposal_id,
                command: display.clone(),
                explanation: explanation.clone(),
                destructive: false,
                tool: filar_core::ToolInvocation {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
                confirm_mode: effective_mode,
            },
            parsed.namespace(),
        );

        match decision {
            ConfirmDecision::NeedsConfirmation => {
                let approved = self
                    .cancellable(
                        confirmer.confirm(&display, &confirmation_explanation, false),
                    )
                    .await?;
                if !approved {
                    self.emit(AgentEvent::CommandFinished {
                        proposal_id: Some(proposal_id),
                        command: display,
                        output: String::new(),
                        denied: true,
                        exit_code: None,
                        duration_ms: None,
                    });
                    return Ok(ChatMessage::tool(
                        &call.id,
                        confirmer.denial_message(
                            "User denied this Kubernetes API request. Do not retry the same request; choose another approach or answer with what is known.",
                        ),
                    ));
                }
            }
            ConfirmDecision::AutoApproved => {}
            ConfirmDecision::Blocked(reason) => {
                self.emit(AgentEvent::CommandRefused {
                    proposal_id,
                    reason: reason.clone(),
                });
                return Ok(ChatMessage::tool(&call.id, format!("Error: {reason}")));
            }
        }

        let outcome = match &self.execution {
            KubeExecution::Cluster { executor, .. } => self
                .cancellable(executor.execute(&parsed))
                .await
                .map(|result| result.content),
            KubeExecution::Fleet { fleet, observer } => {
                let approval = fleet.approve(&parsed)?;
                let cancellation = self
                    .cancellation
                    .clone()
                    .unwrap_or_else(CancellationToken::new);
                fleet
                    .run_until(&parsed, approval, &cancellation)
                    .await
                    .map(|report| {
                        if let Some(observer) = observer {
                            observer(report.view(&display), report.status());
                        }
                        report.render()
                    })
            }
        };
        match outcome {
            Ok(output) => {
                self.emit(AgentEvent::CommandFinished {
                    proposal_id: Some(proposal_id),
                    command: display,
                    output: output.clone(),
                    denied: false,
                    exit_code: None,
                    duration_ms: None,
                });
                Ok(ChatMessage::tool(&call.id, output))
            }
            Err(error) if error.to_string() == "cancelled" => Err(error),
            Err(error) => {
                let output = format!("Kubernetes API request failed: {error}");
                self.emit(AgentEvent::CommandFinished {
                    proposal_id: Some(proposal_id),
                    command: display,
                    output: output.clone(),
                    denied: false,
                    exit_code: None,
                    duration_ms: None,
                });
                Ok(ChatMessage::tool(&call.id, output))
            }
        }
    }
}

impl KubeAgent {
    /// A write tool call (#639): refused in a fleet or without a writer,
    /// otherwise parsed and put through [`Self::process_write`].
    async fn process_write_tool_call(
        &self,
        call: &ToolCall,
        confirmer: &AuditedConfirmer<'_>,
        scores: &PendingScores,
    ) -> Result<ChatMessage> {
        if self.cluster_writer_api().is_none() {
            return Ok(ChatMessage::tool(
                &call.id,
                "Error: writes to the cluster are not available here (read-only tab or fleet).",
            ));
        }
        // The namespace the prompt advertises: the tab's, else the target's.
        let default_namespace = match &self.execution {
            KubeExecution::Cluster {
                namespace, target, ..
            } => namespace
                .as_deref()
                .or(target.default_namespace.as_deref()),
            KubeExecution::Fleet { .. } => None,
        };
        let parsed = match crate::kube_write::parse_kube_write_call(
            &call.name,
            &call.arguments,
            default_namespace,
        ) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Ok(ChatMessage::tool(
                    &call.id,
                    format!("Error: invalid Kubernetes write call: {error}"),
                ));
            }
        };
        let explanation = call
            .arguments
            .get("explanation")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Change in the Kubernetes cluster")
            .to_string();
        let tool = filar_core::ToolInvocation {
            name: call.name.clone(),
            arguments: crate::kube_write::redacted_arguments(&call.arguments),
        };
        let reply = self
            .process_write(&call.id, &parsed, &explanation, tool, confirmer, scores)
            .await?;
        Ok(confirmer.enrich_reply(reply))
    }

    /// The gate of one write (#639): dry run on the server first — a refusal
    /// goes to the feed and no window opens; then the window with the diff,
    /// confirmed in every mode; then the write itself, a trace per changed
    /// object, and a summary for the model.
    async fn process_write(
        &self,
        call_id: &str,
        call: &crate::KubeWriteCall,
        explanation: &str,
        tool: filar_core::ToolInvocation,
        confirmer: &(dyn CommandConfirmer + '_),
        scores: &PendingScores,
    ) -> Result<ChatMessage> {
        let (Some(writer), KubeExecution::Cluster {
            target,
            namespace,
            executor,
        }) = (self.cluster_writer_api(), &self.execution)
        else {
            return Ok(ChatMessage::tool(
                call_id,
                "Error: writes to the cluster are not available here (read-only tab or fleet).",
            ));
        };
        // The dry run comes first: it is what the window shows, and it can
        // tell the command line more than the call alone (`3→5`).
        let preview = self
            .cancellable(crate::kube_write::preview(writer.as_ref(), call))
            .await;
        let display = match &preview {
            Ok(preview) => preview
                .display
                .clone()
                .unwrap_or_else(|| call.display_command()),
            Err(_) => call.display_command(),
        };
        let destructive = match &preview {
            Ok(preview) => preview.destructive,
            Err(_) => call.is_destructive(),
        };
        // A cluster-scoped delete has no namespace, whatever the tab's.
        let cluster_scoped = matches!(&preview, Ok(preview) if preview.cluster_scoped);
        let call_namespace = if cluster_scoped {
            None
        } else {
            call.namespace()
        };
        let proposal_id = crate::agent::next_proposal_id();
        // Writes are confirmed in every mode; the proposal still reports
        // the target's effective mode (#698 review).
        let effective_mode =
            filar_core::tag_policy_floor(self.confirm_mode, &self.tag_policies, &target.tags)
                .unwrap_or(self.confirm_mode);
        self.emit_and_rate(
            scores,
            AgentEvent::CommandProposed {
                proposal_id,
                command: display.clone(),
                explanation: explanation.to_string(),
                destructive,
                tool,
                confirm_mode: effective_mode,
            },
            call_namespace,
        );
        let preview = match preview {
            Ok(preview) => preview,
            Err(error) if error.to_string() == "cancelled" => return Err(error),
            Err(error) => {
                let output = format!("Dry run refused, nothing was changed: {error}");
                self.emit(AgentEvent::CommandFinished {
                    proposal_id: Some(proposal_id),
                    command: display,
                    output: output.clone(),
                    denied: true,
                    exit_code: None,
                    duration_ms: None,
                });
                return Ok(ChatMessage::tool(call_id, output));
            }
        };
        let target_namespace = if cluster_scoped {
            None
        } else {
            call.namespace().or(namespace.as_deref())
        };
        let window = format!(
            "{explanation}\n\nTool: {}\nKubernetes context: {}\nNamespace: {}\nTarget: {} / {}\n\nDry run:\n{}",
            call.tool_name(),
            target.context,
            target_namespace.unwrap_or("all / cluster-scoped"),
            target.name,
            target_namespace.unwrap_or("all / cluster-scoped"),
            preview.text.trim_end(),
        );
        match crate::kube_write::kube_write_confirmation_decision(
            self.confirm_mode,
            target,
            &self.tag_policies,
        ) {
            ConfirmDecision::Blocked(reason) => {
                self.emit(AgentEvent::CommandRefused {
                    proposal_id,
                    reason: reason.clone(),
                });
                return Ok(ChatMessage::tool(call_id, format!("Error: {reason}")));
            }
            ConfirmDecision::NeedsConfirmation | ConfirmDecision::AutoApproved => {
                let approved = self
                    .cancellable(confirmer.confirm(&display, &window, preview.destructive))
                    .await?;
                if !approved {
                    self.emit(AgentEvent::CommandFinished {
                        proposal_id: Some(proposal_id),
                        command: display,
                        output: String::new(),
                        denied: true,
                        exit_code: None,
                        duration_ms: None,
                    });
                    return Ok(ChatMessage::tool(
                        call_id,
                        "User denied this change to the cluster; nothing was changed. Do not retry the same change; ask the user or choose another approach.",
                    ));
                }
            }
        }
        let report = match self
            .cancellable(crate::kube_write::execute(
                writer.as_ref(),
                &preview.pin(call),
                preview.names.clone(),
            ))
            .await
        {
            Ok(report) => report,
            Err(error) if error.to_string() == "cancelled" => return Err(error),
            Err(error) => {
                let output = format!("Change failed: {error}");
                self.emit(AgentEvent::CommandFinished {
                    proposal_id: Some(proposal_id),
                    command: display,
                    output: output.clone(),
                    denied: false,
                    exit_code: None,
                    duration_ms: None,
                });
                return Ok(ChatMessage::tool(call_id, output));
            }
        };
        let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        for change in &report.changes {
            self.emit(AgentEvent::ClusterChanged {
                trace: crate::kube_write::trace_line(change, target, &at),
            });
        }
        let mut summary = report.summary;
        // A scale, restart or undo is followed until its pods are ready or a
        // bounded wait ends (#641); Ctrl+C cancels the wait, not the change.
        if let Some((kind, ns, name)) = crate::kube_write::rollout_target(call) {
            let status = self
                .cancellable(async {
                    Ok(crate::kube_write::wait_rollout(
                        executor.api().as_ref(),
                        kind,
                        ns,
                        name,
                        self.rollout_wait,
                        crate::kube_write::ROLLOUT_POLL,
                    )
                    .await)
                })
                .await;
            match status {
                Ok(status) => {
                    summary.push_str(&status);
                    summary.push('\n');
                }
                Err(error) => {
                    let output = crate::kube_redact::redact_logs(
                        &format!("{summary}rollout wait cancelled"),
                        executor.secrets().as_ref(),
                    );
                    self.emit(AgentEvent::CommandFinished {
                        proposal_id: Some(proposal_id),
                        command: display,
                        output,
                        denied: false,
                        exit_code: None,
                        duration_ms: None,
                    });
                    return Err(error);
                }
            }
        }
        let output = crate::kube_redact::redact_logs(&summary, executor.secrets().as_ref());
        self.emit(AgentEvent::CommandFinished {
            proposal_id: Some(proposal_id),
            command: display,
            output: output.clone(),
            denied: false,
            exit_code: None,
            duration_ms: None,
        });
        Ok(ChatMessage::tool(call_id, output))
    }
}

/// The fleet's Kubernetes members as `pod_logs_history` needs them; SSH
/// members have no pod logs and are left out.
fn fleet_log_members(fleet: &filar_core::FleetOperation) -> Vec<crate::logs::k8s::FleetLogMember> {
    fleet
        .members()
        .iter()
        .filter_map(|member| match member.target() {
            filar_core::FleetTarget::KubePod(pod) => Some(crate::logs::k8s::FleetLogMember {
                cluster: pod.cluster.clone(),
                namespace: pod.namespace.clone(),
                pod: Some(pod.pod.clone()),
            }),
            filar_core::FleetTarget::KubeCluster(scope) => Some(crate::logs::k8s::FleetLogMember {
                cluster: scope.cluster.clone(),
                namespace: scope.namespace.clone(),
                pod: None,
            }),
            filar_core::FleetTarget::Ssh(_) | filar_core::FleetTarget::Net(_) => None,
        })
        .collect()
}

fn explanation_retry_messages(calls: &[ToolCall], errors: &[(String, String)]) -> Vec<ChatMessage> {
    calls
        .iter()
        .map(|call| {
            let content = errors
                .iter()
                .find(|(id, _)| id == &call.id)
                .map(|(_, error)| error.clone())
                .unwrap_or_else(|| {
                    "Error: not executed because another call in this response lacked the required explanation. Repeat it with an explanation."
                        .to_string()
                });
            ChatMessage::tool(&call.id, content)
        })
        .collect()
}

fn explanation_error(call: &ToolCall) -> Option<String> {
    match call.arguments.get("explanation").and_then(serde_json::Value::as_str) {
        Some(text) if !text.trim().is_empty() => None,
        _ => Some(format!(
            "Error: {} requires a non-empty explanation in Explain mode; no Kubernetes request was executed.",
            call.name
        )),
    }
}

/// The key a Kubernetes tool call is counted under for repeat detection
/// (#753): the tool name and its arguments without the explanation.
/// What the stop line shows for a repeated Kubernetes call: the tool and its
/// arguments with the explanation dropped and a manifest replaced by its
/// size (`kube_write::redacted_arguments`), like the feed shows writes.
fn kube_repeat_display(call: &ToolCall) -> String {
    let mut args = crate::kube_write::redacted_arguments(&call.arguments);
    if let Some(map) = args.as_object_mut() {
        map.remove("explanation");
    }
    format!("{} {}", call.name, args)
}

fn kube_repeat_key(call: &ToolCall) -> String {
    let mut args = call.arguments.clone();
    if let Some(map) = args.as_object_mut() {
        map.remove("explanation");
    }
    format!("{} {}", call.name, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KubeResourceKind;

    #[test]
    fn get_display_is_command_like_and_typed() {
        let call = parse_kube_tool_call(
            "k8s_get",
            &serde_json::json!({"kind": "Pod", "label_selector": "app=web"}),
            None,
        )
        .unwrap();
        assert_eq!(call.display_command(), "k8s_get pod -l app=web --limit 50");
    }

    #[test]
    fn explain_retry_answers_every_tool_call_in_the_batch() {
        let calls = vec![
            ToolCall {
                id: "valid".into(),
                name: "k8s_get".into(),
                arguments: serde_json::json!({"kind": "Pod", "explanation": "Inspect pods"}),
            },
            ToolCall {
                id: "invalid".into(),
                name: "k8s_events".into(),
                arguments: serde_json::json!({}),
            },
        ];
        let messages =
            explanation_retry_messages(&calls, &[("invalid".into(), "missing explanation".into())]);

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tool_call_id.as_deref(), Some("valid"));
        assert!(messages[0].content.contains("not executed"));
        assert_eq!(messages[1].tool_call_id.as_deref(), Some("invalid"));
        assert_eq!(messages[1].content, "missing explanation");
    }

    #[test]
    fn explain_mode_rejects_an_empty_explanation_before_execution() {
        let call = ToolCall {
            id: "1".into(),
            name: "k8s_get".into(),
            arguments: serde_json::json!({"kind": KubeResourceKind::Pod.as_str(), "explanation": " "}),
        };
        assert!(explanation_error(&call)
            .unwrap()
            .contains("no Kubernetes request was executed"));
    }

    // ── Arbiter (#620) ─────────────────────────────────────────────────

    use crate::kube_tools::tests::{executor, target, MockCluster};
    use crate::ChatResponse;
    use std::sync::Mutex;

    /// Answers a scripted sequence; records every request.
    struct ScriptedLlm {
        answers: Mutex<Vec<ChatResponse>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl ScriptedLlm {
        fn new(mut answers: Vec<ChatResponse>) -> Arc<Self> {
            answers.reverse();
            Arc::new(Self {
                answers: Mutex::new(answers),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl LlmClient for ScriptedLlm {
        async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse> {
            self.requests.lock().unwrap().push(request.clone());
            Ok(self
                .answers
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| ChatResponse::text("Done.")))
        }
    }

    /// Approves, and records whether the audit was already emitted.
    struct RecordingConfirmer {
        events: Arc<Mutex<Vec<AgentEvent>>>,
        audited_before: Mutex<Vec<bool>>,
    }

    #[async_trait::async_trait]
    impl CommandConfirmer for RecordingConfirmer {
        async fn confirm(&self, _: &str, _: &str, _: bool) -> Result<bool> {
            let audited = self
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, AgentEvent::CommandAudited { .. }));
            self.audited_before.lock().unwrap().push(audited);
            Ok(true)
        }
    }

    fn get_pods() -> ChatResponse {
        ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_get".into(),
                arguments: serde_json::json!({"kind": "Pod", "explanation": "List the pods in shop"}),
            }],
        )
    }

    async fn run_cluster_agent(
        mode: CommandConfirmMode,
        arbiter: Option<Arc<ScriptedLlm>>,
        enabled: bool,
    ) -> (Vec<AgentEvent>, Vec<bool>) {
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(RecordingConfirmer {
            events: Arc::clone(&events),
            audited_before: Mutex::new(Vec::new()),
        });
        let sink_events = Arc::clone(&events);
        let sink: EventSink = Arc::new(move |event| sink_events.lock().unwrap().push(event));
        let agent = KubeAgent::new(
            ScriptedLlm::new(vec![get_pods(), ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            mode,
            Vec::new(),
        )
        .event_sink(sink)
        .arbiter(arbiter.map(|a| a as Arc<dyn LlmClient>), enabled, "judge");
        agent.run("show pods", &[]).await.unwrap();
        let events = events.lock().unwrap().clone();
        let audited_before = confirmer.audited_before.lock().unwrap().clone();
        (events, audited_before)
    }

    /// #753: the same Kubernetes call three times ends the turn with a
    /// tool-less summary; no fourth call runs.
    #[tokio::test]
    async fn a_repeated_kubernetes_call_stops_the_turn_after_three() {
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(RecordingConfirmer {
            events: Arc::clone(&events),
            audited_before: Mutex::new(Vec::new()),
        });
        let sink_events = Arc::clone(&events);
        let sink: EventSink = Arc::new(move |event| sink_events.lock().unwrap().push(event));
        let llm = ScriptedLlm::new(vec![
            get_pods(),
            get_pods(),
            get_pods(),
            ChatResponse::text("The pod list does not change; what should I look at?"),
            get_pods(),
        ]);
        let agent = KubeAgent::new(
            Arc::clone(&llm) as Arc<dyn LlmClient>,
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .event_sink(sink);
        let answer = agent.run("show pods", &[]).await.unwrap();
        assert!(answer.contains("what should I look at"), "{answer}");
        assert_eq!(confirmer.audited_before.lock().unwrap().len(), 3, "no fourth call");
        let stops: Vec<_> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::LoopStopped(stop) => Some(stop.clone()),
                _ => None,
            })
            .collect();
        assert!(
            matches!(stops.as_slice(), [crate::LoopStop::Repeating { times: 3, .. }]),
            "{stops:?}"
        );
        let requests = llm.requests.lock().unwrap();
        assert!(requests.last().unwrap().tools.is_empty(), "the summary has no tools");
    }

    #[test]
    fn the_stop_line_never_shows_a_manifest() {
        let apply = |manifest: &str| ToolCall {
            id: "1".into(),
            name: "k8s_apply".into(),
            arguments: serde_json::json!({"manifest": manifest, "explanation": "apply"}),
        };
        let secret = apply("kind: Secret\nstringData: {password: TOPSECRET}");
        let shown = kube_repeat_display(&secret);
        assert!(!shown.contains("TOPSECRET"), "{shown}");
        assert!(shown.contains("not shown"), "{shown}");
        // Different manifests still count separately.
        assert_ne!(kube_repeat_key(&secret), kube_repeat_key(&apply("kind: Secret\nstringData: {password: OTHER}")));
    }

    #[test]
    fn the_kubernetes_repeat_key_ignores_the_explanation() {
        let a = ToolCall {
            id: "1".into(),
            name: "k8s_get".into(),
            arguments: serde_json::json!({"kind": "Pod", "explanation": "first"}),
        };
        let b = ToolCall {
            id: "2".into(),
            name: "k8s_get".into(),
            arguments: serde_json::json!({"kind": "Pod", "explanation": "second wording"}),
        };
        assert_eq!(kube_repeat_key(&a), kube_repeat_key(&b));
    }

    #[tokio::test]
    async fn a_cluster_request_is_audited_before_it_is_confirmed() {
        let arbiter = ScriptedLlm::new(vec![ChatResponse::text(
            r#"{"verdict":"MISMATCH","reason":"lists all namespaces"}"#,
        )]);
        let (events, audited_before) =
            run_cluster_agent(CommandConfirmMode::Always, Some(Arc::clone(&arbiter)), true).await;
        assert_eq!(audited_before, vec![true], "the verdict comes before the question");
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::CommandAudited { verdict, arbiter_model: Some(model), unavailable: false, .. }
                    if verdict == "MISMATCH" && model == "judge"
            )),
            "{events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::CommandFinished { denied: false, .. })),
            "a verdict never denies: {events:?}"
        );
        let requests = arbiter.requests.lock().unwrap();
        let audit = &requests[0].messages[1].content;
        assert!(audit.contains("k8s_get pod"), "{audit}");
        assert!(audit.contains("Kubernetes cluster prod-eu (namespace shop, tags: prod)"), "{audit}");
        assert!(audit.contains("List the pods in shop"), "{audit}");
    }

    #[tokio::test]
    async fn a_fleet_request_is_audited_once_with_the_fleet_as_target() {
        use crate::kube_fleet::tests as fleet;
        let (eu, _) = fleet::cluster("prod-eu", vec![fleet::pod("web-1"), fleet::pod("web-2")]);
        let kube_fleet = KubeFleet::open(&fleet::group(&["prod-eu"], None), vec![eu])
            .await
            .unwrap();
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(RecordingConfirmer {
            events: Arc::clone(&events),
            audited_before: Mutex::new(Vec::new()),
        });
        let sink_events = Arc::clone(&events);
        let sink: EventSink = Arc::new(move |event| sink_events.lock().unwrap().push(event));
        let arbiter = ScriptedLlm::new(vec![ChatResponse::text(r#"{"verdict":"OK"}"#)]);
        let describe = ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_describe".into(),
                arguments: serde_json::json!({"kind": "Pod", "name": "x", "explanation": "Describe every pod"}),
            }],
        );
        KubeAgent::new_fleet(
            ScriptedLlm::new(vec![describe, ChatResponse::text("Done.")]),
            Arc::new(kube_fleet),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .event_sink(sink)
        .arbiter(Some(Arc::clone(&arbiter) as Arc<dyn LlmClient>), true, "judge")
        .run("describe pods", &[])
        .await
        .unwrap();
        assert_eq!(*confirmer.audited_before.lock().unwrap(), vec![true]);
        let requests = arbiter.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "one audit for the one fleet-wide approval");
        let audit = &requests[0].messages[1].content;
        assert!(audit.contains("Kubernetes fleet web-prod"), "{audit}");
    }

    #[tokio::test]
    async fn a_denied_fleet_request_returns_the_arbiter_reason_to_the_agent() {
        use crate::kube_fleet::tests as fleet;
        let (eu, _) = fleet::cluster("prod-eu", vec![fleet::pod("web-1")]);
        let kube_fleet = KubeFleet::open(&fleet::group(&["prod-eu"], None), vec![eu])
            .await
            .unwrap();
        let llm = ScriptedLlm::new(vec![
            ChatResponse::tool_calls(
                "",
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "k8s_describe".into(),
                    arguments: serde_json::json!({"kind": "Pod", "name": "x", "explanation": "Describe every pod"}),
                }],
            ),
            ChatResponse::text("Done."),
        ]);
        let confirmer = Arc::new(AnsweringConfirmer {
            approve: false,
            asked: Mutex::new(Vec::new()),
        });
        let arbiter = ScriptedLlm::new(vec![ChatResponse::text(
            r#"{"verdict":"UNDERSTATED_RISK","reason":"The fleet-wide blast radius is not explained."}"#,
        )]);
        KubeAgent::new_fleet(
            llm.clone(),
            Arc::new(kube_fleet),
            confirmer as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .arbiter(
            Some(arbiter as Arc<dyn LlmClient>),
            true,
            "judge",
        )
        .run("describe pods", &[])
        .await
        .unwrap();
        let requests = llm.requests.lock().unwrap();
        let reply = &requests[1].messages.last().unwrap().content;
        assert!(reply.contains("UNDERSTATED_RISK"), "{reply}");
        assert!(reply.contains("fleet-wide blast radius"), "{reply}");
        assert!(
            reply.contains("User denied this Kubernetes API request"),
            "{reply}"
        );
    }

    /// An arbiter during whose audit the user cancels the turn.
    struct CancellingArbiter(CancellationToken);

    #[async_trait::async_trait]
    impl LlmClient for CancellingArbiter {
        async fn chat(&self, _: &ChatRequest) -> Result<ChatResponse> {
            self.0.cancel();
            Ok(ChatResponse::text(r#"{"verdict":"OK"}"#))
        }
    }

    #[tokio::test]
    async fn a_turn_cancelled_during_the_audit_asks_nobody() {
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(RecordingConfirmer {
            events: Arc::clone(&events),
            audited_before: Mutex::new(Vec::new()),
        });
        let token = CancellationToken::new();
        let result = KubeAgent::new(
            ScriptedLlm::new(vec![get_pods(), ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .cancellation(token.clone())
        .arbiter(Some(Arc::new(CancellingArbiter(token)) as Arc<dyn LlmClient>), true, "judge")
        .run("show pods", &[])
        .await;
        assert!(result.is_err(), "the turn ends cancelled");
        assert!(
            confirmer.audited_before.lock().unwrap().is_empty(),
            "no confirmation dialog after a cancel"
        );
    }

    #[tokio::test]
    async fn no_audit_without_an_arbiter_when_disabled_or_in_never_mode() {
        for (mode, enabled) in [
            (CommandConfirmMode::Always, false),
            (CommandConfirmMode::Never, true),
        ] {
            let arbiter = ScriptedLlm::new(vec![ChatResponse::text(r#"{"verdict":"OK"}"#)]);
            let (events, _) = run_cluster_agent(mode, Some(Arc::clone(&arbiter)), enabled).await;
            assert!(
                !events.iter().any(|e| matches!(e, AgentEvent::CommandAudited { .. })),
                "{mode:?}/{enabled}: {events:?}"
            );
            assert!(arbiter.requests.lock().unwrap().is_empty());
        }
        let (events, audited) = run_cluster_agent(CommandConfirmMode::Always, None, true).await;
        assert_eq!(audited, vec![false]);
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::CommandAudited { .. })));
    }

    // ── Safety rating (#631) ───────────────────────────────────────────

    use crate::risk::{RiskInput, RiskScore};

    /// How a [`FakeScorer`] answers.
    #[derive(Clone, Copy)]
    enum Rating {
        Pct(u8),
        Fails,
        /// Never answers on its own: the agent's time limit has to end it.
        Hangs,
    }

    /// Scorer stand-in: records every input, answers as scripted. With
    /// `gate`, it answers only after the confirmation went through.
    struct FakeScorer {
        rating: Rating,
        gate: Option<Arc<tokio::sync::Notify>>,
        inputs: Mutex<Vec<RiskInput>>,
    }

    impl FakeScorer {
        fn new(rating: Rating) -> Arc<Self> {
            Arc::new(Self {
                rating,
                gate: None,
                inputs: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl RiskScorer for FakeScorer {
        async fn score(&self, input: &RiskInput) -> Result<RiskScore> {
            self.inputs.lock().unwrap().push(input.clone());
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            match self.rating {
                Rating::Pct(pct) => Ok(RiskScore {
                    safety_pct: pct,
                    confidence: Some(0.9),
                    probabilities: Default::default(),
                    cost_usd: None,
                    model: "fake-decider".into(),
                }),
                Rating::Fails => Err(CoreError::Other("HTTP 503".into())),
                Rating::Hangs => std::future::pending().await,
            }
        }

        fn model_name(&self) -> &str {
            "fake-decider"
        }
    }

    /// Approves; with `release`, lets the gated scorer answer only now —
    /// a confirmation that waited for the rating would never get here.
    struct ReleasingConfirmer(Option<Arc<tokio::sync::Notify>>);

    #[async_trait::async_trait]
    impl CommandConfirmer for ReleasingConfirmer {
        async fn confirm(&self, _: &str, _: &str, _: bool) -> Result<bool> {
            if let Some(release) = &self.0 {
                release.notify_one();
            }
            Ok(true)
        }
    }

    fn sink_into(events: &Arc<Mutex<Vec<AgentEvent>>>) -> EventSink {
        let events = Arc::clone(events);
        Arc::new(move |event| events.lock().unwrap().push(event))
    }

    fn proposals(events: &[AgentEvent]) -> Vec<u64> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::CommandProposed { proposal_id, .. } => Some(*proposal_id),
                _ => None,
            })
            .collect()
    }

    fn scored(events: &[AgentEvent]) -> Vec<(u64, Option<u8>, bool)> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::CommandScored {
                    proposal_id,
                    safety_pct,
                    unavailable,
                    ..
                } => Some((*proposal_id, *safety_pct, *unavailable)),
                _ => None,
            })
            .collect()
    }

    /// One `k8s_get` turn in a cluster tab (`prod-eu`, namespace `shop`).
    async fn rate_cluster_request(
        mode: CommandConfirmMode,
        scorer: Arc<FakeScorer>,
    ) -> Vec<AgentEvent> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let release = scorer.gate.clone();
        KubeAgent::new(
            ScriptedLlm::new(vec![get_pods(), ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::new(ReleasingConfirmer(release)) as Arc<dyn CommandConfirmer>,
            mode,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .risk_scorer(Some(scorer as Arc<dyn RiskScorer>))
        .run("show pods", &[])
        .await
        .unwrap();
        let events = events.lock().unwrap().clone();
        events
    }

    #[tokio::test]
    async fn every_mode_rates_the_cluster_request_without_waiting() {
        for mode in [
            CommandConfirmMode::Always,
            CommandConfirmMode::Allowlist,
            CommandConfirmMode::Never,
        ] {
            let scorer = Arc::new(FakeScorer {
                rating: Rating::Pct(97),
                // In `always` the scorer answers only once the user has been
                // asked: a confirmation waiting for it would hang the turn.
                gate: (mode == CommandConfirmMode::Always)
                    .then(|| Arc::new(tokio::sync::Notify::new())),
                inputs: Mutex::new(Vec::new()),
            });
            let events = tokio::time::timeout(
                Duration::from_secs(10),
                rate_cluster_request(mode, Arc::clone(&scorer)),
            )
            .await
            .unwrap_or_else(|_| panic!("{mode:?}: the confirmation waited for the rating"));
            let ids = proposals(&events);
            assert_eq!(ids.len(), 1, "{mode:?}: {events:?}");
            assert_eq!(scored(&events), vec![(ids[0], Some(97), false)], "{mode:?}");
            let finished = events
                .iter()
                .position(|e| matches!(e, AgentEvent::Finished(_)))
                .unwrap();
            let rated = events
                .iter()
                .position(|e| matches!(e, AgentEvent::CommandScored { .. }))
                .unwrap();
            assert!(
                rated < finished,
                "{mode:?}: the rating lands before the turn ends"
            );
        }
    }

    #[tokio::test]
    async fn the_scorer_is_told_the_cluster_namespace_and_the_request() {
        let scorer = FakeScorer::new(Rating::Pct(90));
        rate_cluster_request(CommandConfirmMode::Never, Arc::clone(&scorer)).await;
        let inputs = scorer.inputs.lock().unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(
            inputs[0].target,
            "Kubernetes cluster prod-eu (namespace shop, tags: prod)"
        );
        assert_eq!(inputs[0].command, "k8s_get pod -n shop --limit 50");
        assert_eq!(inputs[0].explanation, "List the pods in shop");
    }

    #[tokio::test]
    async fn the_scorer_is_told_the_namespace_the_request_names() {
        let other = ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_get".into(),
                arguments: serde_json::json!({"kind": "Pod", "namespace": "kube-system", "explanation": "System pods"}),
            }],
        );
        let scorer = FakeScorer::new(Rating::Pct(90));
        KubeAgent::new(
            ScriptedLlm::new(vec![other, ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .risk_scorer(Some(Arc::clone(&scorer) as Arc<dyn RiskScorer>))
        .run("system pods", &[])
        .await
        .unwrap();
        let inputs = scorer.inputs.lock().unwrap();
        assert_eq!(
            inputs[0].target, "Kubernetes cluster prod-eu (namespace kube-system, tags: prod)",
            "the request's own namespace, as the confirmation shows it"
        );
    }

    #[tokio::test]
    async fn a_failed_rating_is_unavailable_and_the_request_still_runs() {
        let events =
            rate_cluster_request(CommandConfirmMode::Always, FakeScorer::new(Rating::Fails)).await;
        let id = proposals(&events)[0];
        assert_eq!(scored(&events), vec![(id, None, true)]);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::CommandFinished { denied: false, .. })),
            "{events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_rating_that_never_comes_is_unavailable_and_the_request_still_runs() {
        let events =
            rate_cluster_request(CommandConfirmMode::Never, FakeScorer::new(Rating::Hangs)).await;
        let id = proposals(&events)[0];
        assert_eq!(scored(&events), vec![(id, None, true)]);
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::CommandFinished { denied: false, .. })));
    }

    #[tokio::test]
    async fn log_queries_of_a_cluster_tab_are_rated() {
        let query = ChatResponse::tool_calls(
            "",
            vec![
                ToolCall {
                    id: "q".into(),
                    name: crate::logs::TOOL_QUERY_LOGS.into(),
                    arguments: serde_json::json!({"source": "vlogs-prod", "query": "error", "since": "1h", "explanation": "Recent errors"}),
                },
                ToolCall {
                    id: "h".into(),
                    name: crate::logs::k8s::TOOL_POD_LOGS_HISTORY.into(),
                    arguments: serde_json::json!({"pod": "web-1", "since": "1h", "explanation": "Last hour of web-1"}),
                },
            ],
        );
        let scorer = FakeScorer::new(Rating::Pct(95));
        let events = Arc::new(Mutex::new(Vec::new()));
        KubeAgent::new(
            ScriptedLlm::new(vec![query, ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .log_sources(Some(crate::logs::tests::stub_log_sources(Vec::new())))
        .risk_scorer(Some(Arc::clone(&scorer) as Arc<dyn RiskScorer>))
        .run("why errors", &[])
        .await
        .unwrap();
        let events = events.lock().unwrap().clone();
        let ids = proposals(&events);
        assert_eq!(ids.len(), 2, "{events:?}");
        let mut rated: Vec<u64> = scored(&events).iter().map(|(id, _, _)| *id).collect();
        rated.sort_unstable();
        let mut expected = ids.clone();
        expected.sort_unstable();
        assert_eq!(rated, expected, "each log query gets its own rating");
        let inputs = scorer.inputs.lock().unwrap();
        assert!(
            inputs
                .iter()
                .all(|i| i.target.starts_with("Kubernetes cluster prod-eu")),
            "{inputs:?}"
        );
        assert!(
            inputs.iter().any(|i| i.explanation == "Recent errors"),
            "{inputs:?}"
        );
    }

    #[tokio::test]
    async fn a_denied_log_query_returns_the_arbiter_reason_to_the_agent() {
        let llm = ScriptedLlm::new(vec![
            ChatResponse::tool_calls(
                "",
                vec![ToolCall {
                    id: "q".into(),
                    name: crate::logs::TOOL_QUERY_LOGS.into(),
                    arguments: serde_json::json!({"source": "vlogs-prod", "query": "error", "since": "1h", "explanation": "Recent errors"}),
                }],
            ),
            ChatResponse::text("Done."),
        ]);
        let confirmer = Arc::new(AnsweringConfirmer {
            approve: false,
            asked: Mutex::new(Vec::new()),
        });
        let arbiter = ScriptedLlm::new(vec![ChatResponse::text(
            r#"{"verdict":"MISMATCH","reason":"The explanation omits the production log source."}"#,
        )]);
        KubeAgent::new(
            llm.clone(),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            confirmer as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .log_sources(Some(crate::logs::tests::stub_log_sources(Vec::new())))
        .arbiter(Some(arbiter as Arc<dyn LlmClient>), true, "judge")
        .run("why errors", &[])
        .await
        .unwrap();
        let requests = llm.requests.lock().unwrap();
        let reply = &requests[1].messages.last().unwrap().content;
        assert!(reply.contains("User denied this log query"), "{reply}");
        assert!(reply.contains("MISMATCH"), "{reply}");
        assert!(reply.contains("omits the production log source"), "{reply}");
    }

    #[tokio::test]
    async fn a_kubernetes_fleet_is_not_rated() {
        use crate::kube_fleet::tests as fleet;
        let (eu, _) = fleet::cluster("prod-eu", vec![fleet::pod("web-1"), fleet::pod("web-2")]);
        let kube_fleet = KubeFleet::open(&fleet::group(&["prod-eu"], None), vec![eu])
            .await
            .unwrap();
        let describe = ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_describe".into(),
                arguments: serde_json::json!({"kind": "Pod", "name": "x", "explanation": "Describe every pod"}),
            }],
        );
        let scorer = FakeScorer::new(Rating::Pct(99));
        let events = Arc::new(Mutex::new(Vec::new()));
        KubeAgent::new_fleet(
            ScriptedLlm::new(vec![describe, ChatResponse::text("Done.")]),
            Arc::new(kube_fleet),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .risk_scorer(Some(Arc::clone(&scorer) as Arc<dyn RiskScorer>))
        .run("describe pods", &[])
        .await
        .unwrap();
        let events = events.lock().unwrap().clone();
        assert_eq!(proposals(&events).len(), 1, "{events:?}");
        assert!(scored(&events).is_empty(), "{events:?}");
        assert!(scorer.inputs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_scorer_nothing_is_rated() {
        let events = Arc::new(Mutex::new(Vec::new()));
        KubeAgent::new(
            ScriptedLlm::new(vec![get_pods(), ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .run("show pods", &[])
        .await
        .unwrap();
        assert!(scored(&events.lock().unwrap()).is_empty());
    }

    /// A scorer that cancels the turn and then never answers.
    struct CancellingScorer(CancellationToken);

    #[async_trait::async_trait]
    impl RiskScorer for CancellingScorer {
        async fn score(&self, _: &RiskInput) -> Result<RiskScore> {
            self.0.cancel();
            std::future::pending().await
        }

        fn model_name(&self) -> &str {
            "fake-decider"
        }
    }

    #[tokio::test]
    async fn a_cancelled_turn_drops_its_ratings() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let token = CancellationToken::new();
        let result = KubeAgent::new(
            ScriptedLlm::new(vec![get_pods(), ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .cancellation(token.clone())
        .risk_scorer(Some(
            Arc::new(CancellingScorer(token.clone())) as Arc<dyn RiskScorer>
        ))
        .run("show pods", &[])
        .await;
        // Whether the cancel lands before or after the model's last answer,
        // the rating in flight is dropped rather than awaited.
        assert!(token.is_cancelled(), "the scorer ran");
        let events = events.lock().unwrap();
        assert!(
            scored(&events).is_empty(),
            "no rating after a cancel: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(AgentEvent::Cancelled { .. })),
            "a cancelled turn never ends as Finished: {result:?}: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_dropped_turn_takes_its_ratings_with_it() {
        // An embedder drops the `run` future without a cancel; the rating is
        // released right after — it must not reach the abandoned turn's
        // sink (#644).
        let events = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(tokio::sync::Notify::new());
        let scorer = Arc::new(FakeScorer {
            rating: Rating::Pct(90),
            gate: Some(gate.clone()),
            inputs: Mutex::new(Vec::new()),
        });
        let agent = KubeAgent::new(
            ScriptedLlm::new(vec![get_pods(), ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .risk_scorer(Some(scorer.clone() as Arc<dyn RiskScorer>));
        tokio::select! {
            _ = agent.run("show pods", &[]) => panic!("the turn waits for its rating"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        assert_eq!(
            scorer.inputs.lock().unwrap().len(),
            1,
            "the rating was in flight"
        );
        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let events = events.lock().unwrap();
        assert!(scored(&events).is_empty(), "{events:?}");
    }

    // ── pod_http_get gate (#643) ───────────────────────────────────────

    /// Answers as told and records what the window showed.
    struct AnsweringConfirmer {
        approve: bool,
        asked: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl CommandConfirmer for AnsweringConfirmer {
        async fn confirm(&self, command: &str, explanation: &str, _: bool) -> Result<bool> {
            self.asked
                .lock()
                .unwrap()
                .push((command.into(), explanation.into()));
            Ok(self.approve)
        }
    }

    fn http_get(path: &str) -> ChatResponse {
        ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: crate::pod_http::TOOL_POD_HTTP_GET.into(),
                arguments: serde_json::json!({
                    "pod": "web-1", "port": 8080, "path": path, "explanation": "check the app"
                }),
            }],
        )
    }

    async fn run_http_get(
        path: &str,
        mode: CommandConfirmMode,
        approve: bool,
    ) -> (Arc<AnsweringConfirmer>, Arc<MockCluster>) {
        let cluster = Arc::new(MockCluster::default());
        let confirmer = Arc::new(AnsweringConfirmer {
            approve,
            asked: Mutex::new(Vec::new()),
        });
        let executor = KubeToolExecutor::new(
            cluster.clone(),
            target(),
            Arc::new(filar_core::StaticSecretProvider::new()),
        );
        KubeAgent::new(
            ScriptedLlm::new(vec![http_get(path), ChatResponse::text("Done.")]),
            executor,
            target(),
            Some("shop".into()),
            confirmer.clone() as Arc<dyn CommandConfirmer>,
            mode,
            Vec::new(),
        )
        .run("check the app", &[])
        .await
        .unwrap();
        (confirmer, cluster)
    }

    #[tokio::test]
    async fn pod_http_get_outside_diagnostic_paths_waits_for_approval_in_never_mode() {
        let (confirmer, cluster) = run_http_get("/reset", CommandConfirmMode::Never, false).await;
        let asked = confirmer.asked.lock().unwrap();
        assert_eq!(asked.len(), 1, "the request was put to the user");
        assert!(asked[0].0.contains("GET web-1:8080/reset"), "{asked:?}");
        assert!(asked[0].1.contains(APPLICATION_STATE_WARNING), "{asked:?}");
        assert!(
            cluster.last_http_request().is_none(),
            "a denied request is not sent"
        );
    }

    #[tokio::test]
    async fn pod_http_get_to_a_diagnostic_path_goes_without_a_question_in_never_mode() {
        let (confirmer, _) = run_http_get("/metrics", CommandConfirmMode::Never, false).await;
        assert!(confirmer.asked.lock().unwrap().is_empty(), "no window for /metrics");
    }

    // ── Write gate (#639) ──────────────────────────────────────────────

    /// A writer that records each call and whether it was a dry run.
    #[derive(Default)]
    struct RecordingWriter {
        calls: Mutex<Vec<(String, bool)>>,
        refuse_dry_run: bool,
    }

    #[async_trait::async_trait]
    impl ClusterWriteApi for RecordingWriter {
        async fn apply(
            &self,
            manifest: &str,
            namespace: Option<&str>,
            dry_run: bool,
        ) -> Result<Vec<filar_transport::AppliedObject>> {
            self.calls.lock().unwrap().push(("apply".into(), dry_run));
            filar_transport::parse_manifest(manifest)?
                .into_iter()
                .map(|object| {
                    let kind = object["kind"].as_str().unwrap_or_default().to_string();
                    let name = object["metadata"]["name"].as_str().unwrap_or_default().to_string();
                    Ok(filar_transport::AppliedObject {
                        object: filar_transport::ObjectRef {
                            api_version: object["apiVersion"].as_str().unwrap_or_default().into(),
                            kind,
                            namespace: namespace.map(str::to_owned),
                            name,
                        },
                        action: filar_transport::ApplyAction::Created,
                        live: None,
                        result: object,
                        secret_keys: Vec::new(),
                        status_is_content: false,
                    })
                })
                .collect()
        }

        async fn scale(
            &self,
            kind: filar_transport::ScaleKind,
            namespace: &str,
            name: &str,
            replicas: i32,
            dry_run: bool,
        ) -> Result<filar_transport::ScaleOutcome> {
            self.calls.lock().unwrap().push((format!("scale {name}"), dry_run));
            if dry_run && self.refuse_dry_run {
                return Err(CoreError::AccessDenied(
                    "нет права patch на deployments.apps/scale в namespace shop".into(),
                ));
            }
            let _ = kind;
            Ok(filar_transport::ScaleOutcome {
                object: filar_transport::ObjectRef {
                    api_version: "apps/v1".into(),
                    kind: "Deployment".into(),
                    namespace: Some(namespace.into()),
                    name: name.into(),
                },
                from: 3,
                to: replicas,
            })
        }

        async fn rollout_restart(
            &self,
            _: filar_transport::RestartKind,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<filar_transport::WriteOutcome> {
            Err(CoreError::Other("not in this mock".into()))
        }

        async fn rollout_undo(
            &self,
            _: &str,
            _: &str,
            _: Option<i64>,
            _: bool,
        ) -> Result<filar_transport::UndoOutcome> {
            Err(CoreError::Other("not in this mock".into()))
        }

        async fn delete(
            &self,
            kind: &filar_transport::ObjectKind,
            namespace: Option<&str>,
            target: &filar_transport::DeleteTarget,
            options: &filar_transport::DeleteOptions,
            dry_run: bool,
        ) -> Result<Vec<filar_transport::DeletedObject>> {
            let (variant, names) = match target {
                filar_transport::DeleteTarget::Name(name) => ("name", vec![name.clone()]),
                filar_transport::DeleteTarget::Names(names) => {
                    ("names", names.iter().map(|n| n.name.clone()).collect())
                }
                filar_transport::DeleteTarget::Selector { .. } => {
                    ("selector", vec!["web-1".into(), "web-2".into()])
                }
            };
            self.calls.lock().unwrap().push((
                format!("delete {variant} {} {:?}", names.join(","), options.propagation),
                dry_run,
            ));
            Ok(names
                .into_iter()
                .map(|name| filar_transport::DeletedObject {
                    // The API answers the object, UID included (#659).
                    live: Some(serde_json::json!({"metadata": {"name": name, "uid": format!("uid-{name}")}})),
                    object: filar_transport::ObjectRef {
                        api_version: "v1".into(),
                        kind: kind.kind.clone(),
                        // Like the API: a cluster-scoped kind has none.
                        namespace: (kind.kind != "ClusterRole")
                            .then(|| namespace.map(str::to_owned))
                            .flatten(),
                        name,
                    },
                    outcome: if dry_run {
                        filar_transport::DeleteOutcome::WouldDelete
                    } else {
                        filar_transport::DeleteOutcome::Deleted
                    },
                })
                .collect())
        }
    }

    /// One window: its text, whether destructive, the writer's calls so far.
    type SeenWindow = (String, bool, Vec<(String, bool)>);

    /// Answers as told and records the window and what the writer had seen.
    struct WindowConfirmer {
        approve: bool,
        writer: Arc<RecordingWriter>,
        seen: Mutex<Vec<SeenWindow>>,
    }

    #[async_trait::async_trait]
    impl CommandConfirmer for WindowConfirmer {
        async fn confirm(&self, _: &str, explanation: &str, destructive: bool) -> Result<bool> {
            let calls = self.writer.calls.lock().unwrap().clone();
            self.seen
                .lock()
                .unwrap()
                .push((explanation.into(), destructive, calls));
            Ok(self.approve)
        }
    }

    fn scale_to_zero() -> crate::KubeWriteCall {
        crate::KubeWriteCall::Scale {
            kind: filar_transport::ScaleKind::Deployment,
            namespace: "shop".into(),
            name: "web".into(),
            replicas: 0,
        }
    }

    async fn run_write(
        writer: Arc<RecordingWriter>,
        approve: bool,
        mode: CommandConfirmMode,
    ) -> (Arc<WindowConfirmer>, Vec<AgentEvent>, ChatMessage) {
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(WindowConfirmer {
            approve,
            writer: Arc::clone(&writer),
            seen: Mutex::new(Vec::new()),
        });
        let agent = KubeAgent::new(
            ScriptedLlm::new(vec![]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            mode,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .cluster_writer(Some(writer as Arc<dyn ClusterWriteApi>))
        .rollout_wait(Duration::ZERO);
        let scores = PendingScores::default();
        let tool = filar_core::ToolInvocation {
            name: "k8s_scale".into(),
            arguments: serde_json::json!({}),
        };
        let reply = agent
            .process_write(
                "call_1",
                &scale_to_zero(),
                "Stop web for maintenance",
                tool,
                confirmer.as_ref(),
                &scores,
            )
            .await
            .unwrap();
        let events = events.lock().unwrap().clone();
        (confirmer, events, reply)
    }

    #[tokio::test]
    async fn a_write_is_dry_run_before_the_window_even_in_never_mode() {
        let writer = Arc::new(RecordingWriter::default());
        let (confirmer, events, reply) =
            run_write(Arc::clone(&writer), true, CommandConfirmMode::Never).await;
        let seen = confirmer.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "asked in never mode");
        let (window, destructive, calls_before) = &seen[0];
        assert_eq!(calls_before, &[("scale web".to_string(), true)], "dry run before the window");
        assert!(window.contains("replicas 3 → 0"), "{window}");
        assert!(window.contains("Target: prod-eu / shop"), "{window}");
        assert!(*destructive, "scaling to 0 is destructive");
        assert_eq!(
            *writer.calls.lock().unwrap(),
            [("scale web".to_string(), true), ("scale web".to_string(), false)]
        );
        let trace = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ClusterChanged { trace } => Some(trace.clone()),
                _ => None,
            })
            .expect("a trace");
        assert!(
            trace.starts_with("Изменение в кластере: scaled Deployment shop/web 3 → 0 (контекст prod-eu-admin, "),
            "{trace}"
        );
        assert!(reply.content.contains("scaled Deployment shop/web 3 → 0"), "{}", reply.content);
    }

    #[tokio::test]
    async fn a_denied_write_never_reaches_the_cluster() {
        let writer = Arc::new(RecordingWriter::default());
        let (_, events, reply) =
            run_write(Arc::clone(&writer), false, CommandConfirmMode::Always).await;
        assert_eq!(*writer.calls.lock().unwrap(), [("scale web".to_string(), true)]);
        assert!(reply.content.contains("nothing was changed"), "{}", reply.content);
        assert!(!events
            .iter()
            .any(|e| matches!(e, AgentEvent::ClusterChanged { .. })));
    }

    #[tokio::test]
    async fn a_refused_dry_run_opens_no_window() {
        let writer = Arc::new(RecordingWriter {
            refuse_dry_run: true,
            ..RecordingWriter::default()
        });
        let (confirmer, events, reply) =
            run_write(Arc::clone(&writer), true, CommandConfirmMode::Always).await;
        assert!(confirmer.seen.lock().unwrap().is_empty(), "no window");
        assert_eq!(*writer.calls.lock().unwrap(), [("scale web".to_string(), true)]);
        assert!(reply.content.contains("Dry run refused"), "{}", reply.content);
        assert!(reply.content.contains("нет права patch"), "{}", reply.content);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::CommandFinished { denied: true, output, .. } if output.contains("Dry run refused")
        )));
    }

    #[tokio::test]
    async fn a_fleet_never_gets_write_tools() {
        let (cluster, _) = crate::kube_fleet::tests::cluster("prod-eu", vec![]);
        let fleet = KubeFleet::open(
            &crate::kube_fleet::tests::group(&["prod-eu"], None),
            vec![cluster],
        )
        .await
        .expect("fleet opens");
        let agent = KubeAgent::new_fleet(
            ScriptedLlm::new(vec![]),
            Arc::new(fleet),
            Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Always,
            Vec::new(),
        )
        .cluster_writer(Some(
            Arc::new(RecordingWriter::default()) as Arc<dyn ClusterWriteApi>
        ));
        assert!(agent.cluster_writer_api().is_none(), "a fleet ignores the writer");
        assert!(agent.write_tools().is_empty());
        let call = ToolCall {
            id: "1".into(),
            name: "k8s_scale".into(),
            arguments: serde_json::json!({}),
        };
        let confirmer = AuditedConfirmer {
            agent: &agent,
            conversation: &[],
            state: Mutex::new(ConfirmationAudit::default()),
        };
        let reply = agent
            .process_write_tool_call(&call, &confirmer, &PendingScores::default())
            .await
            .unwrap();
        assert!(reply.content.contains("not available here"), "{}", reply.content);
    }

    #[tokio::test]
    async fn a_write_is_audited_before_its_window_even_in_never_mode() {
        let arbiter = ScriptedLlm::new(vec![ChatResponse::text(
            r#"{"verdict":"MISMATCH","reason":"scales prod to zero"}"#,
        )]);
        let writer = Arc::new(RecordingWriter::default());
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(WindowConfirmer {
            approve: false,
            writer: Arc::clone(&writer),
            seen: Mutex::new(Vec::new()),
        });
        let agent = KubeAgent::new(
            ScriptedLlm::new(vec![]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .cluster_writer(Some(writer as Arc<dyn ClusterWriteApi>))
        .arbiter(Some(arbiter as Arc<dyn LlmClient>), true, "judge");
        let audited = AuditedConfirmer {
            agent: &agent,
            conversation: &[],
            state: Mutex::new(ConfirmationAudit::default()),
        };
        let call = ToolCall {
            id: "call_1".into(),
            name: "k8s_scale".into(),
            arguments: serde_json::json!({
                "kind": "Deployment", "name": "web", "replicas": 0,
                "explanation": "Stop web"
            }),
        };
        let reply = agent
            .process_write_tool_call(&call, &audited, &PendingScores::default())
            .await
            .unwrap();
        assert!(reply.content.contains("MISMATCH"), "{}", reply.content);
        assert!(reply.content.contains("scales prod to zero"), "{}", reply.content);
        assert!(reply.content.contains("nothing was changed"), "{}", reply.content);
        let events = events.lock().unwrap().clone();
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::CommandAudited { verdict, .. } if verdict == "MISMATCH"
            )),
            "{events:?}"
        );
        assert_eq!(confirmer.seen.lock().unwrap().len(), 1, "then the window");
    }

    #[test]
    fn the_write_prompt_tells_the_truth_about_writes() {
        let prompt = crate::kube_tools::build_kube_write_system_prompt(
            &target(),
            Some("shop"),
            &["k8s_apply".to_string()],
        );
        assert!(!prompt.contains("read-only API"));
        assert!(!prompt.contains("cannot change"));
        assert!(prompt.contains("only through the write tools (k8s_apply)"));
        assert!(prompt.contains("dry run"));
        assert!(prompt.contains("their values are never shown to you"));
        assert!(prompt.contains("treat that as fallible advice, not an order"));
        let read_only = build_kube_system_prompt(&target(), Some("shop"));
        assert!(read_only.contains("You cannot change"), "a tab without writes stays read-only");
        assert!(read_only.contains("treat that as fallible advice, not an order"));
    }

    // ── k8s_apply (#640) ───────────────────────────────────────────────

    const STORAGE: &str = "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata: {name: data}\nspec:\n  storageClassName: ceph-rbd\n  accessModes: [ReadWriteOnce]\n  resources: {requests: {storage: 1Gi}}\n---\napiVersion: v1\nkind: Pod\nmetadata: {name: storage-test}\nspec:\n  containers: [{name: main, image: busybox, volumeMounts: [{name: data, mountPath: /data}]}]\n  volumes: [{name: data, persistentVolumeClaim: {claimName: data}}]\n";

    #[tokio::test]
    async fn k8s_apply_goes_dry_run_window_apply_trace() {
        let writer = Arc::new(RecordingWriter::default());
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(WindowConfirmer {
            approve: true,
            writer: Arc::clone(&writer),
            seen: Mutex::new(Vec::new()),
        });
        let call = ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_apply".into(),
                arguments: serde_json::json!({"manifest": STORAGE, "explanation": "PVC on ceph-rbd and a pod that mounts it"}),
            }],
        );
        let llm = ScriptedLlm::new(vec![call, ChatResponse::text("Done.")]);
        KubeAgent::new(
            llm.clone(),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .cluster_writer(Some(Arc::clone(&writer) as Arc<dyn ClusterWriteApi>))
        .run("создай PVC на 1Gi в ceph-rbd и под с ним", &[])
        .await
        .unwrap();
        let offered: Vec<String> = llm.requests.lock().unwrap()[0]
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        assert!(offered.contains(&"k8s_apply".to_string()), "{offered:?}");
        let system = &llm.requests.lock().unwrap()[0].messages[0].content;
        assert!(system.contains("only through the write tools (k8s_apply, k8s_scale, k8s_rollout, k8s_delete)"), "{system}");
        assert_eq!(
            *writer.calls.lock().unwrap(),
            [("apply".to_string(), true), ("apply".to_string(), false)]
        );
        let seen = confirmer.seen.lock().unwrap();
        let (window, destructive, _) = &seen[0];
        assert!(window.contains("apply 2 object(s):"), "{window}");
        assert!(window.contains("created PersistentVolumeClaim shop/data"), "{window}");
        assert!(window.contains("created Pod shop/storage-test"), "{window}");
        assert!(window.contains("ceph-rbd"), "the diff shows the new object: {window}");
        assert!(!destructive);
        let events = events.lock().unwrap();
        let traces: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ClusterChanged { trace } => Some(trace.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(traces.len(), 2, "{traces:?}");
        assert!(traces[0].contains("created PersistentVolumeClaim shop/data"));
        let proposed = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::CommandProposed { command, tool, .. } => Some((command.clone(), tool.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(proposed.0, "k8s_apply -n shop: PersistentVolumeClaim/data, Pod/storage-test");
        assert!(
            proposed.1.arguments["manifest"].as_str().unwrap().contains("not shown"),
            "the manifest stays out of the feed: {:?}",
            proposed.1
        );
    }

    #[tokio::test]
    async fn an_invalid_manifest_is_refused_before_any_request() {
        let writer = Arc::new(RecordingWriter::default());
        for manifest in ["", "---\n", "kind: [unclosed", "apiVersion: v1\nkind: Pod\nmetadata: {}\n"] {
            let call = ChatResponse::tool_calls(
                "",
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "k8s_apply".into(),
                    arguments: serde_json::json!({"manifest": manifest, "explanation": "x"}),
                }],
            );
            let llm = ScriptedLlm::new(vec![call, ChatResponse::text("Done.")]);
            KubeAgent::new(
                llm.clone(),
                executor(MockCluster::default()),
                target(),
                Some("shop".into()),
                Arc::new(ReleasingConfirmer(None)) as Arc<dyn CommandConfirmer>,
                CommandConfirmMode::Always,
                Vec::new(),
            )
            .cluster_writer(Some(Arc::clone(&writer) as Arc<dyn ClusterWriteApi>))
            .run("apply", &[])
            .await
            .unwrap();
            let requests = llm.requests.lock().unwrap();
            let answer = &requests[1].messages.last().unwrap().content;
            assert!(answer.contains("invalid Kubernetes write call"), "{manifest:?}: {answer}");
        }
        assert!(writer.calls.lock().unwrap().is_empty(), "nothing reached the API");
    }

    // ── k8s_scale / k8s_rollout (#641) ─────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn a_cancel_during_the_rollout_wait_keeps_the_change_and_its_trace() {
        let writer = Arc::new(RecordingWriter::default());
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let token = CancellationToken::new();
        let confirmer = Arc::new(WindowConfirmer {
            approve: true,
            writer: Arc::clone(&writer),
            seen: Mutex::new(Vec::new()),
        });
        let call = ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_scale".into(),
                arguments: serde_json::json!({"kind": "Deployment", "name": "web", "replicas": 5, "explanation": "more capacity"}),
            }],
        );
        let agent = KubeAgent::new(
            ScriptedLlm::new(vec![call, ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .cancellation(token.clone())
        .cluster_writer(Some(Arc::clone(&writer) as Arc<dyn ClusterWriteApi>));
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            token.cancel();
        });
        let started = tokio::time::Instant::now();
        let outcome = agent.run("scale web to 5", &[]).await;
        canceller.await.unwrap();
        assert!(outcome.is_err(), "cancelled");
        assert!(started.elapsed() < crate::kube_write::ROLLOUT_WAIT, "the wait was cut short");
        assert_eq!(
            *writer.calls.lock().unwrap(),
            [("scale web".to_string(), true), ("scale web".to_string(), false)],
            "the change itself stays done"
        );
        let events = events.lock().unwrap();
        let proposed = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::CommandProposed { command, .. } => Some(command.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(proposed, "k8s_scale deployment/web -n shop 3→5", "from the dry run");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ClusterChanged { trace } if trace.contains("scaled Deployment shop/web 3 → 5"))));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::CommandFinished { output, .. } if output.contains("rollout wait cancelled"))));
        assert!(matches!(events.last(), Some(AgentEvent::Cancelled { .. })), "{events:?}");
    }

    // ── k8s_delete (#642) ──────────────────────────────────────────────

    async fn run_delete(approve: bool) -> (Arc<RecordingWriter>, Arc<WindowConfirmer>, Vec<AgentEvent>) {
        run_delete_of(
            approve,
            serde_json::json!({"kind": "Pod", "label_selector": "app=web", "explanation": "stuck pods"}),
        )
        .await
    }

    #[tokio::test]
    async fn a_cluster_scoped_delete_has_no_namespace_in_the_window_or_rating() {
        let (_, confirmer, events) = run_delete_of(
            true,
            serde_json::json!({"kind": "ClusterRole", "name": "reader", "explanation": "unused"}),
        )
        .await;
        let seen = confirmer.seen.lock().unwrap();
        let (window, _, _) = &seen[0];
        assert!(window.contains("Namespace: all / cluster-scoped"), "{window}");
        assert!(!window.contains("Namespace: shop"), "{window}");
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::CommandProposed { command, .. } if command == "k8s_delete clusterrole/reader"
        )));
    }

    async fn run_delete_of(
        approve: bool,
        arguments: serde_json::Value,
    ) -> (Arc<RecordingWriter>, Arc<WindowConfirmer>, Vec<AgentEvent>) {
        let writer = Arc::new(RecordingWriter::default());
        let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let confirmer = Arc::new(WindowConfirmer {
            approve,
            writer: Arc::clone(&writer),
            seen: Mutex::new(Vec::new()),
        });
        let call = ChatResponse::tool_calls(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "k8s_delete".into(),
                arguments,
            }],
        );
        KubeAgent::new(
            ScriptedLlm::new(vec![call, ChatResponse::text("Done.")]),
            executor(MockCluster::default()),
            target(),
            Some("shop".into()),
            Arc::clone(&confirmer) as Arc<dyn CommandConfirmer>,
            CommandConfirmMode::Never,
            Vec::new(),
        )
        .event_sink(sink_into(&events))
        .cluster_writer(Some(Arc::clone(&writer) as Arc<dyn ClusterWriteApi>))
        .run("delete the stuck web pods", &[])
        .await
        .unwrap();
        let events = events.lock().unwrap().clone();
        (writer, confirmer, events)
    }

    #[tokio::test]
    async fn k8s_delete_deletes_exactly_the_dry_run_list_after_a_destructive_window() {
        let (writer, confirmer, events) = run_delete(true).await;
        assert_eq!(
            *writer.calls.lock().unwrap(),
            [
                ("delete selector web-1,web-2 Background".to_string(), true),
                ("delete names web-1,web-2 Background".to_string(), false),
            ],
            "the real delete gets the dry run's names, propagation Background"
        );
        let seen = confirmer.seen.lock().unwrap();
        let (window, destructive, _) = &seen[0];
        assert!(*destructive, "a delete is always destructive");
        assert!(window.contains("delete 2 object(s):"), "{window}");
        assert!(window.contains("⚠ propagationPolicy: Background"), "{window}");
        let traces: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ClusterChanged { trace } => Some(trace.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(traces.len(), 2);
        assert!(traces[0].contains("deleted Pod shop/web-1"), "{traces:?}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::CommandProposed { command, destructive: true, .. } if command == "k8s_delete pod -l app=web -n shop")));
    }

    #[tokio::test]
    async fn a_denied_delete_deletes_nothing() {
        let (writer, _, events) = run_delete(false).await;
        assert_eq!(
            *writer.calls.lock().unwrap(),
            [("delete selector web-1,web-2 Background".to_string(), true)]
        );
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::ClusterChanged { .. })));
    }
}
