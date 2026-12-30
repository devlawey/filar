//! Event types for communication between the agent and the TUI.
//!
//! The agent runs in a separate tokio task and communicates with the UI
//! via [`TuiEvent`] sent through an mpsc channel. Agent events are forwarded
//! from [`filar_agent::AgentEvent`] (emitted via the agent's `EventSink`),
//! while TUI-specific events (confirmation requests, transport changes) are
//! sent directly by TUI components.

use filar_agent::AgentEvent;
use tokio::sync::oneshot;

use crate::app::SessionId;

/// Events sent to the TUI.
///
/// Agent-originated events arrive as [`TuiEvent::Agent`] wrapping a
/// [`filar_agent::AgentEvent`]. TUI-specific variants handle concerns that
/// don't belong in the engine crate (oneshot channels, spinner state).
#[derive(Debug)]
pub enum TuiEvent {
    /// Forwarded agent event (from the `EventSink`).
    Agent {
        session_id: SessionId,
        event: AgentEvent,
    },

    /// The outcome of the user's own `!cmd` shell escape (#698 review),
    /// with the tab context captured when the command started: the audit
    /// journal records it even if the tab reconnected or closed since.
    /// `event` is `CommandFinished` on success or `Error` on failure; the
    /// UI reset follows separately, so this never looks like an agent turn.
    Shell {
        session_id: SessionId,
        event: AgentEvent,
        command: String,
        target: filar_core::audit::AuditTarget,
        confirm_mode: filar_core::CommandConfirmMode,
        fleet: bool,
    },

    /// The agent is calling the LLM (thinking). TUI-specific: drives the spinner.
    Thinking,

    /// The agent wants to execute a command and needs user confirmation.
    ///
    /// The UI must respond via the included [`oneshot::Sender`]:
    /// `true` = approve, `false` = deny.
    ConfirmationRequest {
        session_id: SessionId,
        command: String,
        explanation: String,
        destructive: bool,
        respond_to: oneshot::Sender<bool>,
    },

    /// The agent asks to confirm one stage of a canary fleet write over
    /// `hosts` (#705). The user may drop hosts: the reply is the approved
    /// subset, or `None` for a denial.
    StageConfirmationRequest {
        session_id: SessionId,
        command: String,
        explanation: String,
        destructive: bool,
        hosts: Vec<String>,
        respond_to: oneshot::Sender<Option<Vec<String>>>,
    },

    /// The transport was switched (e.g. from local to SSH).
    /// The runner uses this to update per-session connection info.
    TransportChanged {
        session_id: SessionId,
        is_local: bool,
        ssh_info: Option<String>,
        /// Optional alias to use for the status bar target_name.
        /// When set, overrides the ssh_info-derived name.
        alias: Option<String>,
        /// `Some` when the tab now runs on a WinRM target (#711); `None`
        /// for local and SSH.
        winrm: Option<crate::app::WinrmTabState>,
        /// `Some` when the tab now runs on a network device (#717).
        net: Option<crate::app::NetTabState>,
        /// `Some` when the tab now runs on a database (#724).
        db: Option<crate::app::DbTabState>,
    },

    /// `!enable` succeeded in a network tab (#717): the device is in
    /// privileged mode for this connection.
    NetPrivileged { session_id: SessionId },

    /// A pending transport swap ended without changing the transport — the
    /// Ctrl+O connect failed. The runner stops folding the abandoned
    /// target's tag-policy floor and settles on the active transport
    /// (#414 review).
    TransportSwapFailed {
        session_id: SessionId,
    },

    /// Working directory for a tab (OSC 7 / later sync). Status bar only.
    CwdChanged {
        session_id: SessionId,
        cwd: String,
    },

    /// Ctrl+O encountered a password target with no cached password.
    /// The UI must switch to password entry mode.
    PasswordNeeded {
        session_id: SessionId,
        /// The target the user wants to connect to.
        target: filar_core::SshTarget,
    },

    /// The history was compacted: the head up to `boundary` is replaced by
    /// `summary`, or left untouched when `summary` is an `Err` (#377).
    ///
    /// `boundary` is echoed back from the request so the app cannot cut a
    /// history that changed while the summary was being produced.
    ///
    /// `usage` is what the summarising request itself cost, and `profile` is
    /// the profile that computed it, captured when the run was spawned. Both
    /// ride along with the result rather than being read from the session when
    /// it arrives: the usage would otherwise go through
    /// [`filar_agent::AgentEvent::TokenUsage`], which also records the size of
    /// the context that was sent and drives compaction — and a summary's prompt
    /// is the head being folded, not the session's context. The profile would
    /// otherwise be read from `pending_llm_profile`, which a later turn can
    /// already have overwritten by then (#387).
    HistoryCompacted {
        session_id: SessionId,
        boundary: usize,
        summary: std::result::Result<String, String>,
        usage: Option<filar_agent::TokenUsage>,
        profile: String,
        /// The session's `history_epoch` when the run was spawned: a result
        /// of a cancelled run, or of a history since replaced, is not applied
        /// even if a newer compaction waits at the same boundary (#819).
        epoch: u64,
    },

    /// A compaction is about to be summarised — arm the session for the
    /// result that follows.
    ///
    /// Sent for every compaction, by the threshold, by `Ctrl+K` and after an
    /// overflow: what the app armed before the run was handed over to the run
    /// and cleared, and the reactive path decides mid-run. Without this the
    /// `HistoryCompacted` that follows is rejected as stale, only the run's
    /// own copy is ever compacted, and the next turn goes out on the full
    /// history again (#378, #819).
    ///
    /// The channel is ordered, so this always lands before the result it
    /// arms, and the stale guard in `apply_compaction` still does its job:
    /// anything that replaces the history in between clears the flag again.
    CompactionStarted {
        session_id: SessionId,
        boundary: usize,
        /// The session's `history_epoch` when the run was spawned. The app
        /// refuses to arm if it has moved since.
        epoch: u64,
    },

    /// A note for the feed that does not end the run.
    ///
    /// Deliberately separate from [`AgentEvent::Error`], which the app treats
    /// as final: it clears the cancellation token and marks the agent idle.
    /// Reporting mid-run progress through that variant would leave a request
    /// in flight that the user can no longer cancel (#378).
    Notice {
        session_id: SessionId,
        text: String,
    },
    /// The person-facing view of a fleet operation (#438), for the side
    /// panel. It carries host output, so it only ever reaches the panel —
    /// never the feed's command block, the transcript or the model.
    FleetSummary {
        session_id: SessionId,
        view: filar_agent::fleet_view::FleetView,
    },
    /// How many hosts of the fleet are answering, as an operation runs
    /// (#439), for the status bar. Counts only.
    FleetStatus {
        session_id: SessionId,
        status: filar_agent::fleet_view::FleetStatus,
    },
}

impl TuiEvent {
    /// The session the event belongs to; `None` is the active one.
    pub fn session_id(&self) -> Option<SessionId> {
        match self {
            Self::Thinking => None,
            Self::Agent { session_id, .. }
            | Self::Shell { session_id, .. }
            | Self::ConfirmationRequest { session_id, .. }
            | Self::StageConfirmationRequest { session_id, .. }
            | Self::TransportChanged { session_id, .. }
            | Self::TransportSwapFailed { session_id, .. }
            | Self::NetPrivileged { session_id, .. }
            | Self::CwdChanged { session_id, .. }
            | Self::PasswordNeeded { session_id, .. }
            | Self::HistoryCompacted { session_id, .. }
            | Self::Notice { session_id, .. }
            | Self::FleetSummary { session_id, .. }
            | Self::FleetStatus { session_id, .. }
            | Self::CompactionStarted { session_id, .. } => Some(*session_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_request_carries_session_id() {
        let sid = SessionId(99);
        let (_tx, _rx) = oneshot::channel();
        let event = TuiEvent::ConfirmationRequest {
            session_id: sid,
            command: "ls".into(),
            explanation: "list".into(),
            destructive: false,
            respond_to: _tx,
        };
        if let TuiEvent::ConfirmationRequest { session_id, .. } = event {
            assert_eq!(session_id, SessionId(99));
        } else {
            panic!("expected ConfirmationRequest");
        }
    }

    #[test]
    fn transport_changed_carries_session_id() {
        let sid = SessionId(42);
        let event = TuiEvent::TransportChanged {
            session_id: sid,
            is_local: false,
            ssh_info: Some("root@10.0.0.5:22".into()),
            alias: None,
            winrm: None,
            net: None,
            db: None,
        };
        if let TuiEvent::TransportChanged { session_id, is_local, ref ssh_info, .. } = event {
            assert_eq!(session_id, SessionId(42));
            assert!(!is_local);
            assert_eq!(ssh_info.as_deref(), Some("root@10.0.0.5:22"));
        } else {
            panic!("expected TransportChanged");
        }
    }

    #[test]
    fn transport_swap_failed_carries_session_id() {
        let event = TuiEvent::TransportSwapFailed { session_id: SessionId(7) };
        if let TuiEvent::TransportSwapFailed { session_id } = event {
            assert_eq!(session_id, SessionId(7));
        } else {
            panic!("expected TransportSwapFailed");
        }
    }
}
