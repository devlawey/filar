//! Agent crate: LLM client, agent loop, and tools.
//!
//! This crate houses:
//! - The [`LlmClient`] trait and its `OpenAiCompatClient` implementation (Stage 4).
//! - The agent loop that orchestrates LLM ↔ tool execution (Stage 5).
//! - Tool definitions (`run_command`, `read_file`, `list_dir`, background jobs) (Stage 5).
//! - Security layer: confirmation, destructive command detection (Stage 5).
//! - Command safety scoring by a decision model, advisory only (#549).
//! - Log sources and the `query_logs` tool: centralised log stores queried
//!   over HTTP inside a fixed frame, answers folded and redaction applied (#579).
//! - Output preprocessors: machine-format command output → typed tables; raw
//!   text remains the fallback (Stage 2.0, fleet).
//! - OS-family detection per host, cached for the session (Stage 2.0, fleet).
//! - Fleet fan-out: one command per host across an operation, bounded by the
//!   group's parallelism limit and a deadline per host (Stage 2.0, fleet).
//! - Fleet result: where each host ended up, including "no contact", and the
//!   summary that always names the silent ones (Stage 2.0, fleet).
//! - Fleet retry: asking the silent hosts again, bounded, and only the silent
//!   ones — safe because fleet work is read-only (Stage 2.0, fleet).
//! - Fleet fold: the hosts' answers compared in code into one difference
//!   table, which is the only thing about an operation the model is given —
//!   no host output ever is (Stage 2.0, fleet).
//! - Fleet gate and executor: one approval for a read-only question over the
//!   whole radius, writes refused before anyone is asked; one `run` fans a
//!   command out and returns the fold (Stage 2.0, fleet).
//! - Fleet credentials: each host's own secret, resolved at fleet entry; a
//!   host without one drops out as skipped (Stage 2.0, fleet).
//! - Fleet view: the person-facing aggregate of an operation — groups of
//!   agreeing hosts with a sample answer, and the hosts without one — for
//!   the UI only, never the model (Stage 2.0, fleet).

pub mod agent;
pub mod arbiter;
pub mod background;
pub mod compaction;
pub mod events;
pub mod fleet_canary;
pub mod fleet_creds;
pub mod fleet_exec;
pub mod fleet_file_fold;
pub mod fleet_fold;
pub mod fleet_gate;
pub mod fleet_result;
pub mod fleet_retry;
pub mod fleet_run;
pub mod fleet_view;
pub mod fleet_write;
pub mod kube_agent;
mod length_recovery;
pub mod kube_fleet;
pub mod kube_fleet_fold;
pub mod kube_redact;
pub mod kube_tools;
pub mod kube_write;
pub mod logs;
pub mod net_config;
pub mod long_wait;
pub mod openai_compat;
pub mod os_probe;
pub mod password_prompt;
pub mod pod_http;
pub mod preprocess;
pub mod risk;
pub mod runbook;
pub mod runbook_replay;
pub mod security;
pub mod sql_gate;
pub mod tools;

// Re-export key types for convenience.
pub use agent::{Agent, AgentBuilder, CanaryFleet};
pub use arbiter::{ArbiterContext, ArbiterVerdict, KubePodTarget, ARBITER_TIMEOUT_SECS};
pub use compaction::{summarise_history, SummaryOutcome, COMPACTION_SYSTEM_PROMPT};
pub use events::{AgentEvent, EventSink, LoopStop};
pub use kube_agent::{KubeAgent, KubeFleetObserver};
pub use kube_fleet::{KubeFleet, KubeFleetApproval, KubeFleetCluster, KubeFleetReport};
pub use kube_redact::{
    redact_logs, KubeToolOutput, CONFIGMAP_VALUE_MAX_CHARS, HIDDEN_VALUE, REVEALED_BY_CONFIG,
};
pub use kube_tools::{
    bind_fleet_call, build_kube_fleet_system_prompt, build_kube_system_prompt,
    kube_call_confirmation_decision, kube_confirmation_decision, kube_tool_definitions, parse_kube_tool_call, KubeResourceKind,
    KubeToolCall, KubeToolExecutor, KubeToolResult, KubeTopResource,
};
pub use kube_write::{
    is_kube_write_tool, kube_write_confirmation_decision, kube_write_tool_definitions,
    parse_kube_write_call, KubeWriteCall, WritePreview, WriteReport,
};
pub use logs::{
    build_log_sources, LogLine, LogQuery, LogResult, LogSource, LogSources, TOOL_QUERY_LOGS,
};
pub use openai_compat::OpenAiCompatClient;
pub use os_probe::OsFamilyProbe;
pub use preprocess::{
    DfPreprocessor, DpkgPreprocessor, IpPreprocessor, JournalctlPreprocessor, LsblkPreprocessor,
    OutputPreprocessor, PreprocessError, PreprocessOutcome, PreprocessedOutput,
    PreprocessorRegistry, PsPreprocessor, RawFallback, RpmPreprocessor, SsPreprocessor,
    SystemctlPreprocessor, VersionPreprocessor,
};
pub use risk::{build_risk_scorer, DecisionsApiScorer, RiskInput, RiskScore, RiskScorer};
pub use runbook::{
    generate_fleet_runbook, generate_runbook, FleetIdentifiers, RunbookOutcome,
    FLEET_RUNBOOK_PROMPT, RUNBOOK_SYSTEM_PROMPT,
};
pub use runbook_replay::{
    extract_replay_plan, parse_replay_plan, parse_step_verdict, replay_step_message, ReplayPlan,
    ReplayPlanOutcome, ReplayStep, StepVerdict, RUNBOOK_REPLAY_PROMPT,
    FLEET_RUNBOOK_MARKER, MAX_REPLAY_RUNBOOK_BYTES, REPLAY_PLAN_SYSTEM_PROMPT, SECRET_PLACEHOLDER,
};
pub use security::{CliConfirmer, CommandConfirmer, ConfirmDecision};
pub use sql_gate::{classify_sql, leaves_transaction_open, SqlClass, SqlTarget, SqlVerdict};
pub use tools::{tool_definitions, ToolKind};

use filar_core::Result;

// ---------------------------------------------------------------------------
// LlmClient trait
// ---------------------------------------------------------------------------

/// Trait abstracting an LLM backend.
///
/// The primary implementation is [`openai_compat::OpenAiCompatClient`] targeting
/// any OpenAI-compatible API. The trait allows swapping models
/// without touching the agent loop.
#[async_trait::async_trait]
pub trait LlmClient: Send + Sync {
    /// Send a chat request and return the model's response.
    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse>;

    /// Send a chat request with streaming, calling `on_delta` for each text
    /// chunk as it arrives. Returns the fully-assembled response.
    ///
    /// Default implementation falls back to non-streaming [`chat`][Self::chat].
    async fn chat_stream(
        &self,
        request: &ChatRequest,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<ChatResponse> {
        // Default: no streaming, just call chat.
        let _ = on_delta; // suppress unused warning in default impl.
        self.chat(request).await
    }
}

// ---------------------------------------------------------------------------
// Request / Response types
// ---------------------------------------------------------------------------

/// A chat request containing the conversation history and available tools.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    /// Conversation messages (system / user / assistant / tool).
    pub messages: Vec<ChatMessage>,
    /// Tool definitions available to the model.
    pub tools: Vec<ToolDef>,
}

/// A single message in the conversation.
#[derive(Debug, Clone)]
pub struct ChatMessage {
    /// Role of the message sender.
    pub role: MessageRole,
    /// Text content of the message.
    pub content: String,
    /// Tool calls made by the assistant (only present on assistant messages).
    pub tool_calls: Vec<ToolCall>,
    /// ID of the tool call this message responds to (only present on tool messages).
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// Create a simple text message (system or user).
    pub fn new(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// Create a system message.
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(MessageRole::System, content)
    }

    /// Create a user message.
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(MessageRole::User, content)
    }

    /// Create an assistant text message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(MessageRole::Assistant, content)
    }

    /// Create an assistant message that requests one or more tool calls.
    pub fn assistant_with_tools(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
        }
    }

    /// Create a tool-result message.
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// Role of a message participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    /// Convert to the string used by the OpenAI-compatible API.
    pub fn as_str(&self) -> &'static str {
        match self {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        }
    }
}

/// A tool call requested by the model.
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Unique ID assigned by the model to this tool call.
    pub id: String,
    /// Name of the tool to call.
    pub name: String,
    /// Arguments as a JSON value.
    pub arguments: serde_json::Value,
}

/// Definition of a tool the model can call.
#[derive(Debug, Clone)]
pub struct ToolDef {
    /// Function / tool name.
    pub name: String,
    /// Human-readable description of what the tool does.
    pub description: String,
    /// JSON Schema describing the parameters.
    pub parameters: serde_json::Value,
}

/// Token usage from the API response.
#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    /// Cost in USD as reported by the provider (OpenRouter `usage.cost`).
    /// `None` when the provider doesn't report cost.
    pub cost: Option<f64>,
}

/// The model's response, containing both text and optional tool calls.
///
/// Both fields are always present — `text` may be empty when the model only
/// requests tool calls, and `tool_calls` is empty for a plain text response.
/// This ensures the streaming preamble is preserved in conversation history
/// even when the model follows it with tool calls.
#[derive(Debug, Clone)]
pub struct ChatResponse {
    /// Text content of the response (may be empty for pure tool calls).
    pub text: String,
    /// Tool calls requested by the model (empty for a final text response).
    pub tool_calls: Vec<ToolCall>,
    /// Token usage reported by the provider, if available.
    pub usage: Option<TokenUsage>,
    /// The actually served model slug, if reported by the provider.
    /// May differ from the requested model (e.g. OpenRouter routing).
    pub model: Option<String>,
}

impl ChatResponse {
    /// Create a text-only response.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: None,
            model: None,
        }
    }

    /// Create a tool-call response with optional preamble text.
    pub fn tool_calls(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            text: text.into(),
            tool_calls,
            usage: None,
            model: None,
        }
    }

    /// Returns `true` if the response contains tool calls.
    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls.is_empty()
    }

    /// Attach token usage data. Chainable.
    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Attach the actually served model slug. Chainable.
    pub fn with_model(mut self, model: String) -> Self {
        self.model = Some(model);
        self
    }
}

// Re-export async_trait.
pub use async_trait::async_trait;
