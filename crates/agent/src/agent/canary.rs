//! The agent side of a canary fleet write (#704).
//!
//! A write in a canary group runs in two stages, and each stage is a
//! proposal of its own — invariant 2 applies twice:
//!
//! 1. **Canary.** [`AgentEvent::CommandProposed`] for the command on the
//!    canary host alone (radius 1, the snapshot to take before and after),
//!    rated by the [`RiskScorer`](crate::risk::RiskScorer) against that
//!    host, audited by the arbiter, then a window. Denied → nothing ran.
//! 2. **Rest.** Only after a passed canary: a second proposal naming the
//!    canary's result (headline only — host output stays in the UI's
//!    [`FleetView`](crate::fleet_view::FleetView)) and the remaining hosts
//!    (radius N), rated and audited against them, then one window listing
//!    every host, from which the user may drop hosts
//!    ([`CommandConfirmer::confirm_hosts`]). Denied → the canary stays
//!    executed and a trace says so.
//!
//! Both windows open in every mode the gate lets through (`always`,
//! `explain`); `never` and `allowlist` never reach this path
//! ([`fleet_gate_for`](crate::fleet_gate::fleet_gate_for)). Each stage that
//! sends the command leaves «Изменение во флоте: …» in the feed and the
//! session export ([`AgentEvent::FleetChanged`]).

use std::sync::Arc;

use filar_core::error::{CoreError, Result};
use filar_core::{CommandConfirmMode, FleetOperation, HostGroup, TagPolicy};
use tracing::info;

use super::{with_cancellation, Agent, ChatMessage, FLEET_CANCEL_GRACE};
use crate::arbiter;
use crate::events::AgentEvent;
use crate::fleet_canary::CanaryReport;
use crate::fleet_exec::FleetExecutor;
use crate::fleet_gate::{fleet_confirm_mode, radius_line, FleetGateContext};
use crate::fleet_write::{FleetWritePlan, SnapshotSpec};
use crate::risk::PendingScores;
use crate::tools;
use crate::ToolDef;
use crate::ToolCall;

/// Argument of `run_command` in a canary fleet: the read-only snapshot.
const ARG_SNAPSHOT: &str = "snapshot_command";
/// Argument of `run_command` in a canary fleet: the expected snapshot.
const ARG_EXPECTED: &str = "expected_snapshot";

/// What a fleet agent needs to run a canary group's staged writes (#704).
#[derive(Clone)]
pub struct CanaryFleet {
    executor: Arc<FleetExecutor>,
    group: HostGroup,
    members: Vec<String>,
    member_tags: Vec<Vec<String>>,
    tag_policies: Vec<TagPolicy>,
}

impl CanaryFleet {
    /// The staged write path of `fleet` through `executor`, which must have
    /// a write connector ([`FleetExecutor::with_write_connector`]).
    /// `tag_policies` tighten the fleet's confirmation mode by the members'
    /// tags (#414).
    pub fn new(
        executor: Arc<FleetExecutor>,
        fleet: &FleetOperation,
        tag_policies: Vec<TagPolicy>,
    ) -> Result<Self> {
        if fleet.policy() != filar_core::HostGroupPolicy::Canary {
            return Err(CoreError::Other(format!(
                "group \"{}\" is not a canary group",
                fleet.group_name()
            )));
        }
        // The windows describe `fleet`; the connections are the executor's
        // own frozen composition — they must be the same operation.
        if executor.built_from() != fleet.id() {
            return Err(CoreError::Other(
                "the fleet executor was built from another composition".into(),
            ));
        }
        Ok(Self {
            executor,
            group: fleet.group().clone(),
            members: fleet.members().iter().map(|m| m.name()).collect(),
            member_tags: fleet
                .members()
                .iter()
                .map(|m| m.target().as_ssh().map(|t| t.tags.clone()).unwrap_or_default())
                .collect(),
            tag_policies,
        })
    }

    /// The gate's view of this fleet under the tab's `mode`.
    pub(super) fn gate_context(&self, mode: CommandConfirmMode) -> FleetGateContext {
        FleetGateContext {
            policy: self.group.policy,
            confirm_mode: fleet_confirm_mode(
                mode,
                &self.tag_policies,
                self.member_tags.iter().map(Vec::as_slice),
            ),
        }
    }

    #[cfg(test)]
    pub(super) fn executor_for_tests(&self) -> Arc<FleetExecutor> {
        Arc::clone(&self.executor)
    }

    fn canary_host(&self) -> &str {
        self.group.canary.canary_host.as_deref().unwrap_or("")
    }
}

/// The prompt paragraph for a canary group; must match what the agent does.
pub(super) fn canary_prompt(canary: &CanaryFleet) -> String {
    let snapshot = if canary
        .group
        .canary
        .requirements()
        .contains(&filar_core::CanaryRequirement::SnapshotMatches)
    {
        format!(
            "This group REQUIRES a snapshot: pass {ARG_SNAPSHOT} (a read-only command that \
             prints the state the change affects, e.g. `systemctl is-active nginx`) and \
             {ARG_EXPECTED} (what it must print after the change); without them the write \
             is refused."
        )
    } else {
        format!(
            "Optionally pass {ARG_SNAPSHOT} (a read-only command that prints the state the \
             change affects) and {ARG_EXPECTED} (what it should print after the change); the \
             user then sees the state before and after on the canary."
        )
    };
    format!(
        "CANARY GROUP: this group is not read-only. A command that changes state is not \
         refused: it runs in two stages, each approved by the user in its own window. \
         Stage 1 runs it on the canary host {host} alone. Only if it exits 0 (and the \
         snapshot matches when one is required) and the user approves again, stage 2 runs \
         it on the remaining hosts; the user may leave hosts out. If the canary fails, \
         times out or is cancelled, no other host receives the command. Nothing is rolled \
         back: a denied stage 2 leaves the canary changed. {snapshot} You get a one-line \
         canary verdict, then the usual summary. The quoting limits above apply to read-only \
         commands only. These CANARY rules take precedence over the read-only rule above.",
        host = canary.canary_host()
    )
}

/// The fleet tool set with the snapshot arguments on `run_command`.
pub(super) fn canary_tool_definitions(mode: CommandConfirmMode) -> Vec<ToolDef> {
    let mut defs = tools::fleet_tool_definitions(mode);
    for def in &mut defs {
        if def.name == tools::TOOL_RUN_COMMAND {
            if let Some(props) = def.parameters["properties"].as_object_mut() {
                props.insert(
                    ARG_SNAPSHOT.into(),
                    serde_json::json!({
                        "type": "string",
                        "description": "Canary write only: a read-only command printing the state \
                            the change affects, run on the canary before and after."
                    }),
                );
                props.insert(
                    ARG_EXPECTED.into(),
                    serde_json::json!({
                        "type": "string",
                        "description": "Canary write only: what snapshot_command must print after \
                            the change."
                    }),
                );
            }
        }
    }
    defs
}

fn snapshot_from(args: &serde_json::Value) -> Option<SnapshotSpec> {
    let command = args.get(ARG_SNAPSHOT)?.as_str()?.trim();
    if command.is_empty() {
        return None;
    }
    let expected_after = args
        .get(ARG_EXPECTED)
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some(SnapshotSpec {
        command: command.to_string(),
        expected_after,
    })
}

#[cfg(test)]
pub(super) fn snapshot_from_for_tests(args: &serde_json::Value) -> Option<SnapshotSpec> {
    snapshot_from(args)
}

/// The time stamp of a trace line.
fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// The stage-1 window text: what runs where and what is captured.
fn stage_one_explanation(explanation: &str, plan: &FleetWritePlan, group: &str) -> String {
    let mut text = String::new();
    if !explanation.trim().is_empty() {
        text.push_str(explanation.trim());
        text.push('\n');
    }
    text.push_str(&format!(
        "Canary write, stage 1 of 2 (group {group}): runs {}.",
        radius_line(&[plan.canary_host().to_string()])
    ));
    match plan.snapshot() {
        Some(spec) => {
            text.push_str(&format!("\nSnapshot before and after: `{}`", spec.command));
            if let Some(expected) = &spec.expected_after {
                text.push_str(&format!(" (expected after: {})", expected.trim()));
            }
            text.push('.');
        }
        None => text.push_str("\nNo state snapshot."),
    }
    let rest = plan.rest().len();
    if rest > 0 {
        text.push_str(&format!(
            "\nThe other {rest} host(s) are asked about separately, only if the canary passes."
        ));
    }
    text
}

/// The stage-2 window text: the canary's verdict and the remaining hosts.
/// The canary's output and snapshots are not repeated here — the arbiter
/// and the audit journal read this text; the UI shows them from the view.
fn stage_two_explanation(
    explanation: &str,
    plan: &FleetWritePlan,
    canary: &CanaryReport,
    group: &str,
) -> String {
    let mut text = String::new();
    if !explanation.trim().is_empty() {
        text.push_str(explanation.trim());
        text.push('\n');
    }
    text.push_str(&format!(
        "Canary write, stage 2 of 2 (group {group}): runs {}.\n{}",
        radius_line(plan.rest()),
        canary.headline()
    ));
    if let Some(diff) = &canary.diff {
        let changed = diff.lines().count();
        text.push_str(&if changed == 0 {
            "\nCanary snapshot unchanged.".to_string()
        } else {
            format!("\nCanary snapshot changed: {changed} line(s); the diff is in the side panel.")
        });
    }
    text
}

/// The user's answer to a stage window.
enum StageAnswer {
    /// These hosts (a non-empty subset of the offered ones, in order).
    Approved(Vec<String>),
    /// The user said no.
    Denied,
    /// The window expired without an answer.
    TimedOut,
}

/// The finish output and tool text of an expired stage window.
const CONFIRM_TIMED_OUT: &str = "Confirmation timed out";

impl Agent {
    /// Ask `confirmer` about one stage, under the confirmation timeout and
    /// the turn's cancellation.
    async fn confirm_stage(
        &self,
        command: &str,
        explanation: &str,
        destructive: bool,
        hosts: &[String],
    ) -> Result<StageAnswer> {
        let ask = self
            .confirmer
            .confirm_hosts(command, explanation, destructive, hosts);
        let answer = match self.confirm_timeout {
            Some(limit) => {
                match tokio::time::timeout(limit, with_cancellation(self.cancellation.as_ref(), ask))
                    .await
                {
                    Ok(answer) => answer?,
                    Err(_) => return Ok(StageAnswer::TimedOut),
                }
            }
            None => with_cancellation(self.cancellation.as_ref(), ask).await?,
        };
        // Only hosts that were offered, in their order; an empty list is a no.
        let picked: Vec<String> = match answer {
            Some(picked) => hosts.iter().filter(|h| picked.contains(h)).cloned().collect(),
            None => Vec::new(),
        };
        Ok(if picked.is_empty() {
            StageAnswer::Denied
        } else {
            StageAnswer::Approved(picked)
        })
    }

    /// Run `fut` (a stage on the fleet executor) to its end. On the turn's
    /// cancellation the executor is told to stop and the stage is awaited
    /// for its partial result within [`FLEET_CANCEL_GRACE`]; the second
    /// value is `true` when the turn was cancelled.
    async fn run_stage<T>(
        &self,
        executor: &FleetExecutor,
        fut: impl std::future::Future<Output = Result<T>>,
    ) -> (Option<Result<T>>, bool) {
        tokio::pin!(fut);
        let Some(token) = self.cancellation.as_ref() else {
            return (Some(fut.await), false);
        };
        tokio::select! {
            biased;
            result = &mut fut => (Some(result), false),
            _ = token.cancelled() => {
                let _ = filar_transport::CommandExecutor::cancel(executor).await;
                match tokio::time::timeout(FLEET_CANCEL_GRACE, &mut fut).await {
                    Ok(result) => (Some(result), true),
                    Err(_) => (None, true),
                }
            }
        }
    }

    fn propose(
        &self,
        tc: &ToolCall,
        proposal_id: u64,
        command: &str,
        explanation: &str,
        destructive: bool,
        mode: CommandConfirmMode,
    ) {
        self.emit(AgentEvent::CommandProposed {
            proposal_id,
            command: command.to_string(),
            explanation: explanation.to_string(),
            destructive,
            tool: filar_core::ToolInvocation {
                name: tc.name.clone(),
                arguments: tc.arguments.clone(),
            },
            confirm_mode: mode,
        });
    }

    fn finish(&self, proposal_id: u64, command: &str, output: String, denied: bool, exit: Option<i32>) {
        self.emit(AgentEvent::CommandFinished {
            proposal_id: Some(proposal_id),
            command: command.to_string(),
            output,
            denied,
            exit_code: exit,
            duration_ms: None,
        });
    }

    /// Stage 2 was not approved — denied or expired. The canary already
    /// ran and stays changed; the trace and the tool text say so.
    #[allow(clippy::too_many_arguments)]
    fn stage_two_refused(
        &self,
        tc: &ToolCall,
        proposal_id: u64,
        display_command: &str,
        plan: &FleetWritePlan,
        group: &str,
        headline: &str,
        timed_out: bool,
        audit: Option<&arbiter::AuditResult>,
    ) -> ChatMessage {
        let command = plan.command();
        info!(command, timed_out, "canary stage 2 not approved");
        let output = if timed_out { CONFIRM_TIMED_OUT.to_string() } else { String::new() };
        self.finish(proposal_id, display_command, output, true, None);
        let how = if timed_out { "не подтверждён (истекло время)" } else { "отклонён" };
        self.emit(AgentEvent::FleetChanged {
            trace: format!(
                "Изменение во флоте: этап 2 {how} — `{command}` выполнена только на канарейке {}, \
                 остальные {} хост(ов) её не получили (группа {group}, {})",
                plan.canary_host(),
                plan.rest().len(),
                now()
            ),
        });
        let base = format!(
            "{}: the command ran on the canary {} only and was not rolled back; the other hosts \
             received nothing. {headline}",
            if timed_out {
                "Stage 2 confirmation timed out, treated as denied"
            } else {
                "Stage 2 denied by user"
            },
            plan.canary_host()
        );
        let text = if timed_out { base } else { arbiter::denial_message(&base, audit) };
        ChatMessage::tool(&tc.id, text)
    }

    /// Both stages of a canary write (#704). See the module docs.
    pub(super) async fn run_canary_write(
        &self,
        tc: &ToolCall,
        parsed: &tools::ParsedToolCall,
        display_command: String,
        conversation: &[ChatMessage],
        scores: &PendingScores,
    ) -> Result<ChatMessage> {
        let Some(canary) = self.canary.as_ref() else {
            return Err(CoreError::Other("canary path without a canary fleet".into()));
        };
        let command = parsed.command.as_str();
        let group = canary.group.name.clone();
        let destructive = crate::security::is_destructive(command);
        // The tag-tightened fleet mode (#414) the gate let through — always
        // or explain — is the mode of both stages, their audits included.
        let mode = canary.gate_context(self.confirm_mode).confirm_mode;

        // ── Stage 1: the canary ──────────────────────────────────────
        let first = crate::agent::next_proposal_id();
        scores.note_proposal(first);
        // A long wait is refused before any window, as on the ordinary
        // path (#323): it would only burn the canary's deadline.
        if let Some(msg) = crate::long_wait::reject_long_wait(command) {
            self.propose(tc, first, &display_command, &parsed.explanation, destructive, mode);
            self.finish(first, &display_command, msg.clone(), false, None);
            return Ok(ChatMessage::tool(&tc.id, msg));
        }
        let plan = match FleetWritePlan::new(
            command,
            &canary.group,
            &canary.members,
            snapshot_from(&tc.arguments),
        ) {
            Ok(plan) => plan,
            Err(e) => {
                // Nothing to ask about: the plan itself is refused.
                self.propose(tc, first, &display_command, &parsed.explanation, destructive, mode);
                let reason = e.to_string();
                self.emit(AgentEvent::CommandRefused {
                    proposal_id: first,
                    reason: reason.clone(),
                });
                return Ok(ChatMessage::tool(
                    &tc.id,
                    format!("Error: {reason}. Nothing was sent to any host."),
                ));
            }
        };
        let canary_target = vec![plan.canary_host().to_string()];
        let explanation = stage_one_explanation(&parsed.explanation, &plan, &group);
        self.propose(tc, first, &display_command, &explanation, destructive, mode);
        let target = format!("canary host {} of fleet group {group}", plan.canary_host());
        self.spawn_risk_score_for(scores, first, command, &explanation, target.clone());
        let audit = self
            .run_command_audit_for(
                command, &explanation, destructive, conversation, &tc.name, &target, mode,
            )
            .await;
        match self
            .confirm_stage(&display_command, &explanation, destructive, &canary_target)
            .await?
        {
            StageAnswer::Approved(_) => {}
            StageAnswer::Denied => {
                info!(command, "canary stage 1 denied");
                self.finish(first, &display_command, String::new(), true, None);
                return Ok(ChatMessage::tool(
                    &tc.id,
                    arbiter::denial_message(
                        "Stage 1 (canary) denied by user: nothing ran on any host. Try a different approach.",
                        audit.as_ref(),
                    ),
                ));
            }
            StageAnswer::TimedOut => {
                self.finish(first, &display_command, CONFIRM_TIMED_OUT.into(), true, None);
                return Ok(ChatMessage::tool(
                    &tc.id,
                    "Stage 1 (canary) confirmation timed out. Treating as denied: nothing ran on any host.",
                ));
            }
        }
        self.emit(AgentEvent::FleetChanged {
            trace: format!(
                "Изменение во флоте: этап 1 (канарейка) — `{command}` на {} (группа {group}, {})",
                plan.canary_host(),
                now()
            ),
        });
        let executor = Arc::clone(&canary.executor);
        let (report, cancelled) = self.run_stage(&executor, executor.run_canary(&plan)).await;
        let report = match report {
            Some(Ok(report)) => report,
            Some(Err(e)) => {
                return Ok(self.tool_failure(&tc.id, command, display_command, e, first));
            }
            None => return Err(CoreError::Other("cancelled".into())),
        };
        let headline = report.headline();
        self.finish(first, &display_command, headline.clone(), false, report.exit_code);
        if cancelled {
            return Err(CoreError::Other("cancelled".into()));
        }
        if !report.passed() || plan.rest().is_empty() {
            return Ok(ChatMessage::tool(&tc.id, headline));
        }

        // ── Stage 2: the rest ────────────────────────────────────────
        let second = crate::agent::next_proposal_id();
        scores.note_proposal(second);
        let explanation = stage_two_explanation(&parsed.explanation, &plan, &report, &group);
        self.propose(tc, second, &display_command, &explanation, destructive, mode);
        let target = format!(
            "fleet group {group}, {} host(s): {}",
            plan.rest().len(),
            plan.rest().join(", ")
        );
        self.spawn_risk_score_for(scores, second, command, &explanation, target.clone());
        let audit = self
            .run_command_audit_for(
                command, &explanation, destructive, conversation, &tc.name, &target, mode,
            )
            .await;
        let answer = self
            .confirm_stage(&display_command, &explanation, destructive, plan.rest())
            .await?;
        let approved = match answer {
            StageAnswer::Approved(hosts) => hosts,
            denied_or_expired => {
                let timed_out = matches!(denied_or_expired, StageAnswer::TimedOut);
                return Ok(self.stage_two_refused(tc, second, &display_command, &plan, &group, &headline, timed_out, audit.as_ref()));
            }
        };
        let excluded: Vec<String> = plan
            .rest()
            .iter()
            .filter(|h| !approved.contains(h))
            .cloned()
            .collect();
        let plan = plan.excluding(&excluded)?;
        self.emit(AgentEvent::FleetChanged {
            trace: format!(
                "Изменение во флоте: этап 2 — `{command}` на {} (группа {group}, {})",
                plan.rest().join(", "),
                now()
            ),
        });
        let (result, cancelled) = self.run_stage(&executor, executor.run_rest(&plan, &report)).await;
        let mut result = match result {
            Some(Ok(result)) => result,
            Some(Err(e)) => {
                return Ok(self.tool_failure(&tc.id, command, display_command, e, second));
            }
            None => return Err(CoreError::Other("cancelled".into())),
        };
        if !excluded.is_empty() {
            result.stdout.push_str(&format!(
                "\nLeft out by the user (received nothing): {}",
                excluded.join(", ")
            ));
        }
        let text = self.truncate_output(&result.stdout);
        self.finish(second, &display_command, text.clone(), false, result.exit_code);
        if cancelled {
            return Err(CoreError::Other("cancelled".into()));
        }
        Ok(ChatMessage::tool(&tc.id, text))
    }
}
