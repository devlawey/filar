//! UI-agnostic agent events for external frontends.
//!
//! The [`AgentEvent`] enum is the public event contract between the agent
//! loop and any frontend (TUI, Telegram bot, mobile app).  It is emitted via
//! an [`EventSink`] — a simple callback closure set on [`AgentBuilder`].
//!
//! Frontends MUST handle the `_` catch-all arm because the enum is
//! `#[non_exhaustive]` — new variants may be added in future versions
//! without a breaking change.

use std::sync::Arc;

/// Events emitted by the agent during its processing loop.
///
/// This enum is **public API** — external frontends (Telegram bot, mobile
/// app) depend on it.  The `#[non_exhaustive]` attribute ensures that
/// frontends handle unknown variants gracefully.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AgentEvent {
    /// The agent started processing a user prompt.
    Started,

    /// A text chunk arrived during LLM streaming.
    ///
    /// The frontend should append this to the current streaming text block.
    TextDelta(String),

    /// The agent wants to execute a command and may need user confirmation.
    ///
    /// Emitted **before** the confirmer is called.  The frontend can use
    /// this to show a pending command block or update UI state.
    CommandProposed {
        /// Identifier of this proposal, unique within the process (#549).
        /// A later [`AgentEvent::CommandScored`] carries the same id, so a
        /// frontend can attach an asynchronous safety rating to its command.
        proposal_id: u64,
        /// The command to execute.
        command: String,
        /// Human-readable explanation of what the command does.
        explanation: String,
        /// Whether the command is flagged as destructive.
        destructive: bool,
        /// The tool call behind the command — name and original arguments
        /// (#525). Frontends keep it on the chat block so the history can be
        /// replayed to the model as a real tool call.
        tool: filar_core::ToolInvocation,
        /// The agent's effective confirmation mode for this proposal (#698):
        /// the builder's mode, possibly tightened by a tag policy. A
        /// frontend's own tab setting may be looser and must not stand in
        /// for it in the audit record.
        confirm_mode: filar_core::CommandConfirmMode,
    },

    /// A proposed command was refused by policy before anyone was asked
    /// (#698): the confirm gate blocked it (read-only policy, destructive
    /// command in a mode that never runs one, a fleet gate refusal of a
    /// per-host approval). No confirmation window opens and no
    /// [`CommandFinished`](AgentEvent::CommandFinished) follows; the reason
    /// goes to the model as tool context. The audit journal records the
    /// refusal from this event instead of guessing from output text.
    CommandRefused {
        /// The `proposal_id` of the refused [`CommandProposed`].
        ///
        /// [`CommandProposed`]: AgentEvent::CommandProposed
        proposal_id: u64,
        /// Why the gate refused the command.
        reason: String,
    },

    /// Independent arbiter verdict on a command awaiting confirmation.
    ///
    /// Emitted after [`CommandProposed`] and **before** the confirmer runs.
    /// The arbiter never auto-approves or auto-denies — this is advisory only.
    CommandAudited {
        /// Verdict label: `AGREE`, `MISMATCH`, `UNDERSTATED_RISK`,
        /// `CONTRADICTS_EVIDENCE`, or `UNAVAILABLE`.
        verdict: String,
        /// One-sentence reason (empty when `AGREE`).
        reason: String,
        /// Display name / slug of the arbiter model (if known).
        arbiter_model: Option<String>,
        /// `true` when the audit could not be completed (timeout, error, bad JSON).
        unavailable: bool,
    },

    /// Safety rating of a proposed command by the risk scorer (#549).
    ///
    /// Emitted asynchronously after the [`CommandProposed`] with the same
    /// `proposal_id` — possibly after its [`CommandFinished`], since scoring
    /// never delays confirmation or execution. Advisory only: it has no effect
    /// on whether the command runs. Only emitted when a scorer is configured,
    /// only for the agent's own commands, never after [`Cancelled`].
    ///
    /// [`CommandProposed`]: AgentEvent::CommandProposed
    /// [`CommandFinished`]: AgentEvent::CommandFinished
    /// [`Cancelled`]: AgentEvent::Cancelled
    CommandScored {
        /// The `proposal_id` of the rated command.
        proposal_id: u64,
        /// 0–100, where 100 = completely safe. `None` when unavailable.
        safety_pct: Option<u8>,
        /// The model's confidence in the rating, when reported.
        confidence: Option<f32>,
        /// The scorer's model.
        model: String,
        /// Cost of the rating in USD, when reported.
        cost_usd: Option<f64>,
        /// `true` when the rating could not be obtained (timeout, HTTP error,
        /// unexpected response).
        unavailable: bool,
    },

    /// A log query (`query_logs`, `pod_logs_history`) answered (#584) — for
    /// the UI only, never part of the conversation. Sent just before the
    /// matching [`AgentEvent::CommandFinished`], whose `command` it repeats.
    LogQueryFinished {
        /// The command line of the call, as in `CommandFinished`.
        command: String,
        /// Log source name.
        source: String,
        /// Its query language.
        language: String,
        /// The query sent to the store.
        query: String,
        /// Window start, RFC 3339 UTC.
        start: String,
        /// Window end, RFC 3339 UTC.
        end: String,
        /// Lines returned.
        lines: usize,
        /// More data existed than was returned.
        truncated: bool,
        /// The returned lines, redacted, at most [`crate::logs::tool::UI_LINES`],
        /// as `time message` — what the folded view stands for.
        raw: Vec<String>,
    },

    /// A write to a Kubernetes cluster was executed (#639): one trace line
    /// per changed object, «Изменение в кластере: <действие> <вид> <ns>/<имя>
    /// (контекст …, время)». For the feed and the session export, like the
    /// debug-container trace; never part of the conversation.
    ClusterChanged {
        /// The trace line.
        trace: String,
    },

    /// The SQL gate classified a proposed query (#722): one trace line,
    /// «SQL-гейт: <класс> (<причины>) — <цель>», emitted right after
    /// [`AgentEvent::CommandProposed`] and before any confirmation. For the
    /// feed, the session export and the audit journal; never part of the
    /// conversation.
    SqlClassified {
        /// The proposal the query belongs to.
        proposal_id: u64,
        /// The query's class.
        class: crate::sql_gate::SqlClass,
        /// The trace line.
        trace: String,
    },

    /// A stage of a canary fleet write was sent to hosts, or stage 2 was
    /// declined after the canary ran (#704): «Изменение во флоте: …». For
    /// the feed and the session export, like [`AgentEvent::ClusterChanged`];
    /// never part of the conversation. The per-host audit records come
    /// from the fleet views.
    FleetChanged {
        /// The trace line.
        trace: String,
    },

    /// A command was executed (or did not run — see `denied`).
    CommandFinished {
        /// The `proposal_id` of the originating [`CommandProposed`], when
        /// the outcome belongs to a proposal (#698 review). `None` for a
        /// frontend's own shell escape, which has no proposal. A terminal
        /// event carries the identity so a late outcome of a cancelled
        /// operation cannot be attributed to the next turn's proposal.
        ///
        /// [`CommandProposed`]: AgentEvent::CommandProposed
        proposal_id: Option<u64>,
        /// The command that was processed.
        command: String,
        /// Command output. When `denied`: empty if the user said no, or a
        /// short reason if the command was stopped without the user's
        /// answer (confirmation timed out; the fleet gate refused a write —
        /// #435).
        output: String,
        /// `true` if the command did not run: denied by the user, or refused
        /// before the user could be asked.
        denied: bool,
        /// Exit code of the executed command (#698). `None` when the command
        /// did not run or the executor reported no code.
        exit_code: Option<i32>,
        /// Wall-clock execution duration in milliseconds (#698). `None` when
        /// the command did not run or the executor reported no duration.
        duration_ms: Option<u64>,
    },

    /// The agent finished and produced a final answer.
    Finished(String),

    /// Token usage reported by the LLM provider for the current exchange.
    /// Each call to the model produces one of these events (intermediate
    /// tool-call iterations each get their own).
    TokenUsage {
        tokens_in: u64,
        tokens_out: u64,
        /// Cost in USD (e.g. 0.0412). None when provider doesn't report.
        cost: Option<f64>,
        /// The actually served model slug. None when not reported.
        model: Option<String>,
        /// `true` when this usage is from the command arbiter, not the main agent loop.
        arbiter: bool,
    },

    /// The agent encountered an error (network, LLM, transport).
    Error(String),

    /// The agent stopped working on its own (#753): it kept repeating the
    /// same command, or it ran out of loop iterations. The frontend shows
    /// [`LoopStop::line`] as one line; the turn then ends with a final,
    /// tool-less answer from the model (what was done, what failed, what
    /// next), or with no answer if that call failed.
    LoopStopped(LoopStop),

    /// The agent was cancelled by the user via a `CancellationToken`.
    ///
    /// This is a terminal event — no further events will be emitted after it.
    /// The chat history remains consistent: any partial response or tool result
    /// produced before cancellation is preserved.
    Cancelled {
        /// The `proposal_id` of the command the turn was working on, when
        /// one was proposed (#698 review). `None` when the turn had not
        /// proposed anything. Lets a consumer match the cancellation to its
        /// proposal instead of guessing by session.
        proposal_id: Option<u64>,
    },
}

/// Why the agent loop stopped on its own (#753).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoopStop {
    /// The same command was proposed `times` times in one turn.
    Repeating {
        /// The repeated command (as the model wrote it, whitespace
        /// normalised, cut to a display length).
        command: String,
        /// How many times it was proposed.
        times: usize,
    },
    /// The turn used all `max` loop iterations.
    IterationLimit {
        /// The iteration limit.
        max: usize,
    },
}

impl LoopStop {
    /// One line for the feed and the session export.
    pub fn line(&self) -> String {
        match self {
            Self::Repeating { command, times } => format!(
                "Agent stopped: the same command was proposed {times} times ({command}). Asking the model to summarise instead of repeating."
            ),
            Self::IterationLimit { max } => format!(
                "agent loop exceeded maximum iterations ({max}). Asking the model for a summary."
            ),
        }
    }
}

/// A callback for delivering [`AgentEvent`]s to a frontend.
///
/// Set via [`AgentBuilder::event_sink`](crate::AgentBuilder::event_sink).
/// If not set, events are silently dropped (no-op).
pub type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;
