//! Application state for the TUI.
//!
//! [`App`] holds the chat history, current input, mode, and pending
//! confirmation requests. It is updated by both terminal events (keyboard)
//! and agent events (from the agent task).

use filar_core::{ChatBlock, CommandConfirmMode, SessionMeta, SessionStore, StaticSecretProvider};
use ratatui::layout::Rect;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::event::TuiEvent;
use crate::terminal::{key_to_bytes, TerminalModel};
use crate::ui::layout_cache::ChatLayoutCache;
use crate::ui::Theme;
use tracing::{info, warn};

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

// ---------------------------------------------------------------------------
// App mode
// ---------------------------------------------------------------------------

/// The current interaction mode of the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    /// Waiting for user input (agent chat mode).
    Normal,
    /// Agent is processing (LLM call or command execution in progress).
    Thinking,
    /// Waiting for the user to approve or deny a command.
    Confirming,
    /// Interactive terminal mode — raw PTY/SSH terminal emulator.
    Interactive,
    /// Secure password input mode — input is masked with asterisks.
    PasswordInput,
}

// ---------------------------------------------------------------------------
// Mouse hit-testing
// ---------------------------------------------------------------------------

/// Which zone of the UI a mouse click landed on.
///
/// Produced by [`App::hit_test`] to route mouse events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    /// Inside the chat content; `line_idx` is the index into `layout_cache.lines`.
    Chat { line_idx: usize },
    /// Inside the chat area but below all content (empty space).
    ChatEmpty,
    /// On the scrollbar track/thumb.
    Scrollbar,
    /// Inside the input field.
    Input,
    /// On the status bar (top line).
    StatusBar,
    /// On the help bar (bottom line).
    HelpBar,
    /// On a confirm dialog button (`true` = approve, `false` = deny).
    ConfirmButton(bool),
    /// On the "↓ N new" scroll indicator.
    ScrollIndicator,
    /// Outside any interactive zone.
    Outside,
}

/// The kind of mouse drag in progress (if any).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// Dragging the scrollbar thumb.
    Scrollbar,
    /// Dragging to select text in the chat area.
    Selection,
}

/// A text selection in the chat area.
///
/// Line coordinates are in `layout_cache.lines` index space (not screen rows),
/// so the selection survives scrolling; columns belong to the displayed text.
/// `anchor` is where the mouse went
/// down; `head` tracks the current drag position.  Normalised order is
/// computed at render/copy time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Line index where the selection started.
    pub anchor_line: usize,
    /// Column (char offset within the displayed line) where the selection started.
    pub anchor_col: usize,
    /// Line index of the current selection head (follows the mouse).
    pub head_line: usize,
    /// Column of the current selection head.
    pub head_col: usize,
}

impl Selection {
    /// Return `(start, end)` as normalised `(line, col)` pairs where
    /// `start <= end` lexicographically.
    pub fn normalised(&self) -> ((usize, usize), (usize, usize)) {
        let a = (self.anchor_line, self.anchor_col);
        let h = (self.head_line, self.head_col);
        if a <= h {
            (a, h)
        } else {
            (h, a)
        }
    }

    /// Whether the selection is empty (anchor == head).
    pub fn is_empty(&self) -> bool {
        self.anchor_line == self.head_line && self.anchor_col == self.head_col
    }
}

/// An action triggered by clicking a help-bar item.
///
/// Each clickable help-bar item stores its `Rect` and associated `HelpAction`
/// in [`App::helpbar_zones`] during render.  When a click lands on the help
/// bar, [`App::handle_mouse`] looks up the zone and executes the action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpAction {
    /// Send the current input (Enter in Normal mode).
    Send,
    /// Insert `!` prefix for shell escape.
    Shell,
    /// Toggle interactive terminal mode (Ctrl+T).
    Terminal,
    /// Enter password input mode (Ctrl+P).
    Password,
    /// Quit the application (Ctrl+Q). In Confirming denies first; in Thinking
    /// cancels the running agent; then shuts down gracefully.
    Quit,
    /// Cancel the current work (Ctrl+Z / Ctrl+C): stop the agent in Thinking or
    /// deny in Confirming, without quitting.
    CancelWork,
    /// Switch confirm selection (Tab).
    Switch,
    /// Confirm with the selected button (Enter in Confirming).
    Confirm,
    /// Approve the command (a/y).
    Approve,
    /// Deny the command (d/n).
    Deny,
    /// Send password (Enter in PasswordInput).
    SendPassword,
    /// Cancel password input (Esc).
    Cancel,
}

// ---------------------------------------------------------------------------
// Pending confirmation
// ---------------------------------------------------------------------------

/// A pending confirmation request from the agent.
pub struct PendingConfirm {
    pub command: String,
    pub explanation: String,
    pub destructive: bool,
    /// Where the answer goes; taken by [`PendingConfirm::reply`].
    pub(crate) respond_to: Option<ConfirmReply>,
    /// A canary stage window (#705): the hosts in `radius` and which of
    /// them the user left out. `None` for an ordinary confirmation.
    pub(crate) stage: Option<StagePick>,
    /// Arbiter verdict label (`AGREE`, `MISMATCH`, …) when audit completed.
    pub audit_verdict: Option<String>,
    /// One-sentence arbiter reason (empty when `AGREE`).
    pub audit_reason: String,
    /// Model that produced the arbiter verdict.
    pub audit_model: Option<String>,
    /// `true` when the arbiter audit was unavailable.
    pub audit_unavailable: bool,
    /// Fleet hosts the command runs on (#435); empty outside a fleet. One
    /// approval covers all of them — the dialog shows the count, and the
    /// names on `l`.
    pub radius: Vec<String>,
    /// The member list is expanded in the dialog.
    pub radius_expanded: bool,
    /// Whether the radius contains SSH hosts, pods or cluster scopes.
    pub(crate) radius_kind: FleetRadiusKind,
    /// Cluster and namespace context shown next to a pod count.
    pub(crate) radius_context: Option<String>,
    /// `proposal_id` of the command, to show its safety rating (#551).
    pub proposal_id: Option<u64>,
    /// Scroll of the dialog body (#658): rows hidden above. A new dialog is
    /// a new `PendingConfirm`, so it always starts at the top.
    pub(crate) scroll: usize,
    /// Set by each render: the largest useful `scroll` (0 = everything fits)
    /// and the rows one page moves.
    pub(crate) scroll_max: usize,
    pub(crate) scroll_page: usize,
    /// The command contains a password the user typed in the chat (#752):
    /// the dialog warns in red and shows the value masked.
    pub chat_password: bool,
}

/// Where a confirmation's answer goes.
#[derive(Debug)]
pub(crate) enum ConfirmReply {
    /// An ordinary window: approve or deny.
    Bool(oneshot::Sender<bool>),
    /// A canary stage window (#705): the approved hosts, or `None`.
    Hosts(oneshot::Sender<Option<Vec<String>>>),
}

/// The host list of a canary stage window (#705): one flag per host of
/// `PendingConfirm::radius`, and the host the arrows point at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagePick {
    pub(crate) excluded: Vec<bool>,
    pub(crate) cursor: usize,
}

impl StagePick {
    /// Every one of `n` hosts included, the cursor on the first.
    pub(crate) fn new(n: usize) -> Self {
        Self {
            excluded: vec![false; n],
            cursor: 0,
        }
    }

    /// How many hosts stay included.
    pub(crate) fn included(&self) -> usize {
        self.excluded.iter().filter(|x| !**x).count()
    }

    /// Move the cursor by `delta`, within the list.
    pub(crate) fn move_by(&mut self, delta: isize) {
        let last = self.excluded.len().saturating_sub(1);
        self.cursor = if delta < 0 {
            self.cursor.saturating_sub(delta.unsigned_abs())
        } else {
            (self.cursor + delta.unsigned_abs()).min(last)
        };
    }

    /// Leave out or bring back the host under the cursor.
    pub(crate) fn toggle(&mut self) {
        if let Some(flag) = self.excluded.get_mut(self.cursor) {
            *flag = !*flag;
        }
    }
}

impl PendingConfirm {
    /// Send the answer (once): for a stage window, the included hosts.
    pub(crate) fn reply(&mut self, approved: bool) {
        match self.respond_to.take() {
            Some(ConfirmReply::Bool(tx)) => {
                let _ = tx.send(approved);
            }
            Some(ConfirmReply::Hosts(tx)) => {
                let hosts = approved.then(|| {
                    let excluded = self.stage.as_ref().map(|s| s.excluded.as_slice()).unwrap_or(&[]);
                    self.radius
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| !excluded.get(*i).copied().unwrap_or(false))
                        .map(|(_, h)| h.clone())
                        .collect()
                });
                let _ = tx.send(hosts);
            }
            None => {}
        }
    }

    /// The body has rows that do not fit: scrolling keys move the dialog.
    pub(crate) fn scrolls(&self) -> bool {
        self.scroll_max > 0
    }

    /// Move the body by `delta` rows, within what the last render allowed.
    pub(crate) fn scroll_by(&mut self, delta: isize) {
        let moved = if delta < 0 {
            self.scroll.saturating_sub(delta.unsigned_abs())
        } else {
            self.scroll.saturating_add(delta.unsigned_abs())
        };
        self.scroll = moved.min(self.scroll_max);
    }
}

/// Member noun used by fleet confirmation and status displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FleetRadiusKind {
    Hosts,
    Pods,
    Clusters,
}

impl FleetRadiusKind {
    pub(crate) fn noun(self, count: usize) -> &'static str {
        match (self, count) {
            (Self::Hosts, 1) => "host",
            (Self::Hosts, _) => "hosts",
            (Self::Pods, 1) => "pod",
            (Self::Pods, _) => "pods",
            (Self::Clusters, 1) => "cluster",
            (Self::Clusters, _) => "clusters",
        }
    }
}

/// The member kind shown by fleet confirmation and status displays.
pub(crate) fn fleet_radius_kind(operation: &filar_core::FleetOperation) -> FleetRadiusKind {
    if operation
        .members()
        .iter()
        .any(|member| matches!(member.target(), filar_core::FleetTarget::KubePod(_)))
    {
        FleetRadiusKind::Pods
    } else if operation
        .members()
        .iter()
        .any(|member| matches!(member.target(), filar_core::FleetTarget::KubeCluster(_)))
    {
        FleetRadiusKind::Clusters
    } else {
        match operation.group().kube.as_ref() {
            Some(kube) if kube.selector.is_some() => FleetRadiusKind::Pods,
            Some(_) => FleetRadiusKind::Clusters,
            None => FleetRadiusKind::Hosts,
        }
    }
}

/// Whether an operation uses typed Kubernetes calls rather than SSH commands.
pub(crate) fn is_kube_fleet(operation: &filar_core::FleetOperation) -> bool {
    operation.group().kube.is_some()
        || operation.members().iter().any(|member| {
            matches!(
                member.target(),
                filar_core::FleetTarget::KubePod(_) | filar_core::FleetTarget::KubeCluster(_)
            )
        })
}

/// Cluster and namespace context for a pod fleet's confirmation radius.
fn kube_radius_context(operation: &filar_core::FleetOperation) -> Option<String> {
    if fleet_radius_kind(operation) != FleetRadiusKind::Pods {
        return None;
    }
    let mut clusters = Vec::new();
    let mut namespaces = Vec::new();
    for member in operation.members() {
        let filar_core::FleetTarget::KubePod(pod) = member.target() else {
            continue;
        };
        if !clusters.contains(&pod.cluster) {
            clusters.push(pod.cluster.clone());
        }
        if !namespaces.contains(&pod.namespace) {
            namespaces.push(pod.namespace.clone());
        }
    }
    (!clusters.is_empty() && !namespaces.is_empty())
        .then(|| format!("{} / {}", clusters.join(", "), namespaces.join(", ")))
}

/// Safety rating of one proposed command by the risk scorer (#551).
#[derive(Debug, Clone, PartialEq)]
pub enum SafetyScore {
    /// Asked for, not answered yet.
    Pending,
    /// 0–100, where 100 = completely safe.
    Ready {
        pct: u8,
        confidence: Option<f32>,
        model: String,
    },
    /// The scorer could not rate it (timeout, HTTP error, …).
    Unavailable { model: String },
}

/// How a safety percentage reads against the configured thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafetyLevel {
    /// At or above `warn_below`.
    Safe,
    /// Between `danger_below` and `warn_below`.
    Warn,
    /// Below `danger_below`.
    Danger,
    /// Pending or unavailable.
    Muted,
}

/// Confidence below which the percentage is marked as approximate (`~`).
pub const LOW_SAFETY_CONFIDENCE: f32 = 0.5;

impl SafetyScore {
    /// Short label: `88%`, `~62%`, `rating…`, `unavailable`.
    pub fn label(&self) -> String {
        match self {
            SafetyScore::Pending => "rating…".to_string(),
            SafetyScore::Ready {
                pct, confidence, ..
            } => {
                let approx = matches!(confidence, Some(c) if *c < LOW_SAFETY_CONFIDENCE);
                format!("{}{pct}%", if approx { "~" } else { "" })
            }
            SafetyScore::Unavailable { .. } => "unavailable".to_string(),
        }
    }

    /// The rating as written after a command in the session export and the
    /// runbook transcript (#663): `· safety 88%`, `· safety 34% ⛔ danger`,
    /// `· safety: unavailable`, `· safety: not rated yet`.
    pub fn export_note(&self, thresholds: (u8, u8)) -> String {
        match self {
            SafetyScore::Pending => "· safety: not rated yet".to_string(),
            SafetyScore::Unavailable { .. } => "· safety: unavailable".to_string(),
            SafetyScore::Ready { .. } => {
                let marker = match self.level(thresholds) {
                    SafetyLevel::Danger => " ⛔ danger",
                    SafetyLevel::Warn => " ⚠ warn",
                    SafetyLevel::Safe | SafetyLevel::Muted => "",
                };
                format!("· safety {}{marker}", self.label())
            }
        }
    }

    /// The scorer's model, when the rating came back (ready or unavailable).
    fn model(&self) -> Option<&str> {
        match self {
            SafetyScore::Ready { model, .. } | SafetyScore::Unavailable { model } => Some(model),
            SafetyScore::Pending => None,
        }
    }

    /// Level for colouring, given `(warn_below, danger_below)`.
    pub fn level(&self, thresholds: (u8, u8)) -> SafetyLevel {
        match self {
            SafetyScore::Ready { pct, .. } => {
                let (warn_below, danger_below) = thresholds;
                if *pct < danger_below {
                    SafetyLevel::Danger
                } else if *pct < warn_below {
                    SafetyLevel::Warn
                } else {
                    SafetyLevel::Safe
                }
            }
            _ => SafetyLevel::Muted,
        }
    }
}

/// A chat message held back because it seems to carry a password (#752).
#[derive(Debug, Clone)]
pub struct PendingChatPassword {
    /// The message as typed.
    pub text: String,
    /// The values found in it.
    pub found: Vec<crate::chat_password::ChatPassword>,
}

/// Safety ratings of the blocks of an exported history (#663), for
/// [`messages_to_markdown_rated`].
///
/// `by_block` is keyed by the index into the exported list — `folded_history`
/// followed by `messages`, as [`App::full_history`] returns it. Empty (the
/// default) means the export reads exactly as it did before ratings existed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportSafety {
    /// Rating of each rated command block, by index into the exported history.
    pub by_block: HashMap<usize, SafetyScore>,
    /// `(warn_below, danger_below)` the levels are read against.
    pub thresholds: (u8, u8),
}

impl ExportSafety {
    /// Header line naming the scorer and its thresholds, so a percentage can
    /// be read without the config; `None` when no rating came back.
    fn header(&self) -> Option<String> {
        let models: std::collections::BTreeSet<&str> = self
            .by_block
            .values()
            .filter_map(SafetyScore::model)
            .collect();
        if models.is_empty() {
            return None;
        }
        let models: Vec<&str> = models.into_iter().collect();
        let (warn_below, danger_below) = self.thresholds;
        Some(format!(
            "Safety scorer: {}, warn below {warn_below}%, danger below {danger_below}%",
            models.join(", ")
        ))
    }
}

/// Pending arbiter audit result, stored until `ConfirmationRequest` merges it.
#[derive(Debug, Clone)]
pub struct PendingAudit {
    pub verdict: String,
    pub reason: String,
    pub arbiter_model: Option<String>,
    pub unavailable: bool,
}

impl PendingConfirm {
    /// Create a pending confirmation (audit fields default to empty/unavailable).
    pub fn new(
        command: String,
        explanation: String,
        destructive: bool,
        respond_to: oneshot::Sender<bool>,
    ) -> Self {
        Self {
            command,
            explanation,
            destructive,
            respond_to: Some(ConfirmReply::Bool(respond_to)),
            stage: None,
            audit_verdict: None,
            audit_reason: String::new(),
            audit_model: None,
            audit_unavailable: false,
            radius: Vec::new(),
            radius_expanded: false,
            radius_kind: FleetRadiusKind::Hosts,
            radius_context: None,
            proposal_id: None,
            scroll: 0,
            scroll_max: 0,
            scroll_page: 0,
            chat_password: false,
        }
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

/// One line of the host-selection overlay view (#415).
///
/// Targets are grouped under their primary tag; this is the plain view
/// model the overlay renders and navigation walks (headers are skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostSelectRow {
    /// "Enter a pod" in a cluster tab with a namespace (#565). Selection
    /// index [`ENTER_POD_SELECTION`], never a host.
    EnterPod,
    /// Non-selectable group header. `tag: None` is the trailing untagged
    /// bucket; `count` is the group's host count.
    Header { tag: Option<String>, count: usize },
    /// The local machine (flat selection index 0).
    Local,
    /// SSH target at `ssh_targets[i]` (flat selection index `i + 1`).
    Target(usize),
    /// Non-selectable header of the Kubernetes cluster section (#575).
    KubeHeader { count: usize },
    /// Kubernetes cluster at `kube_clusters[cluster]`.
    Kube { cluster: usize, selection: usize },
    /// Non-selectable header of the host-group section (#432).
    GroupsHeader { count: usize },
    /// Host group at `host_groups[group]` — enters the fleet layer (#432).
    /// `selection` is its flat index after local, SSH targets and clusters,
    /// so the existing local and SSH indices keep their meaning.
    Group { group: usize, selection: usize },
    /// Non-selectable header of the WinRM section (#711).
    WinrmHeader { count: usize },
    /// WinRM target at `winrm_targets[target]` (#711). `selection` is its
    /// flat index after every host group.
    Winrm { target: usize, selection: usize },
    /// Non-selectable header of the network-device section (#717).
    NetHeader { count: usize },
    /// Network target at `net_targets[target]` (#717). `selection` is its
    /// flat index after every WinRM target.
    Net { target: usize, selection: usize },
    /// Non-selectable header of the database section (#724).
    DbHeader { count: usize },
    /// Database target at `db_targets[target]` (#724). `selection` is its
    /// flat index after every network target.
    Db { target: usize, selection: usize },
}

impl HostSelectRow {
    /// Flat selection index (0 = local, `i + 1` = `ssh_targets[i]`) if the
    /// row is selectable — the contract `ctrl_o_selection` and the runner
    /// expect.
    pub(crate) fn selection_index(&self) -> Option<usize> {
        match self {
            HostSelectRow::Header { .. }
            | HostSelectRow::KubeHeader { .. }
            | HostSelectRow::GroupsHeader { .. }
            | HostSelectRow::WinrmHeader { .. }
            | HostSelectRow::NetHeader { .. }
            | HostSelectRow::DbHeader { .. } => None,
            HostSelectRow::EnterPod => Some(ENTER_POD_SELECTION),
            HostSelectRow::Local => Some(0),
            HostSelectRow::Target(i) => Some(i + 1),
            HostSelectRow::Kube { selection, .. }
            | HostSelectRow::Group { selection, .. }
            | HostSelectRow::Winrm { selection, .. }
            | HostSelectRow::Net { selection, .. }
            | HostSelectRow::Db { selection, .. } => Some(*selection),
        }
    }
}

pub mod pod_tab;
pub mod runbook_replay;
pub mod slash_palette;
pub mod split;
pub mod winrm_tab;
pub use winrm_tab::WinrmTabState;
pub mod net_tab;
pub use net_tab::NetTabState;
pub mod db_tab;
pub use db_tab::DbTabState;
pub use pod_tab::{DebugProposal, KubePodConnectRequest, KubePodListRequest, KubePodSelect, PodChoice};

/// Flat Ctrl+O selection index of [`HostSelectRow::EnterPod`]: outside the
/// host range, so it can never be taken for a target (#565).
pub(crate) const ENTER_POD_SELECTION: usize = usize::MAX;

/// What the feed shows about one answered log query (#584).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogDetail {
    /// The call's command line (links the detail to its block).
    pub command: String,
    /// Source name.
    pub source: String,
    /// Query language.
    pub language: String,
    /// Window start and end, RFC 3339 UTC.
    pub start: String,
    /// Window end.
    pub end: String,
    /// Lines returned.
    pub lines: usize,
    /// More data existed.
    pub truncated: bool,
    /// The returned lines, redacted.
    pub raw: Vec<String>,
}

impl LogDetail {
    /// The one-line summary under the block header.
    pub fn summary(&self) -> String {
        // Dates only when the window crosses a UTC day, else it reads as
        // running backwards (23:55–00:05).
        let same_day = self.start.get(..10) == self.end.get(..10);
        let clock = |t: &str| {
            if same_day {
                t.get(11..16).unwrap_or(t).to_string()
            } else {
                format!("{} {}", t.get(5..10).unwrap_or(""), t.get(11..16).unwrap_or(t)).trim().to_string()
            }
        };
        let mut out = format!(
            "{} · {} · {}–{} UTC · {} line{}",
            self.source,
            self.language,
            clock(&self.start),
            clock(&self.end),
            self.lines,
            if self.lines == 1 { "" } else { "s" }
        );
        if self.truncated {
            out.push_str(" · truncated");
        }
        out
    }
}

/// Whether `tool` is a log query (#579, #583).
pub fn is_log_tool(tool: &str) -> bool {
    tool == filar_agent::TOOL_QUERY_LOGS || tool == filar_agent::logs::k8s::TOOL_POD_LOGS_HISTORY
}

/// Exact explanation for actions that require a shell in a cluster tab (#575).
pub const KUBE_SHELL_REFUSAL: &str = "во вкладке кластера нет шелла; войдите в под — Ctrl+E";

/// Kubernetes identity and namespace of one tab. Live API clients stay in the runner.
#[derive(Debug, Clone)]
pub struct KubeTabState {
    pub target: filar_core::KubeCluster,
    pub namespace: Option<String>,
    pub connection_id: u64,
    /// `Some` for a pod tab: a shell in a pod's container (#565). `None` for
    /// a cluster tab, which has no shell.
    pub pod: Option<KubePodTabState>,
}

/// The pod of a pod tab (#565): how to find it and what its shell reports.
#[derive(Debug, Clone, PartialEq)]
pub struct KubePodTabState {
    /// Address the tab connects and reconnects by.
    pub pod_ref: filar_core::PodRef,
    /// Pod the shell runs in, once connected (it changes when the pod is
    /// replaced and the shell follows the selector).
    pub pod: Option<String>,
    /// Container the shell runs in, once connected.
    pub container: Option<String>,
    /// Limits and security settings of that container, from the pod spec.
    pub limits: Option<filar_core::PodLimits>,
    /// `Some(target)` when the tab's container is an ephemeral debug
    /// container attached to container `target` (#576).
    pub debug_target: Option<String>,
}

impl KubePodTabState {
    /// A pod tab that has not connected yet.
    pub fn pending(pod_ref: filar_core::PodRef) -> Self {
        Self {
            pod_ref,
            pod: None,
            container: None,
            limits: None,
            debug_target: None,
        }
    }

    /// Why Ctrl+T has no pod shell to open a terminal in (#605): the tab is
    /// still connecting, or it is connected but its shell is gone (lost
    /// connection, reconnect in progress).
    pub fn terminal_unavailable_message(&self) -> String {
        match &self.pod {
            None => format!(
                "под {} ещё подключается — повторите Ctrl+T после подключения",
                self.display_pod()
            ),
            Some(pod) => format!(
                "шелл пода {pod} недоступен (соединение потеряно или идёт переподключение) — \
                 повторите Ctrl+T позже"
            ),
        }
    }

    /// Pod name to show: the live one, else the requested name or selector.
    pub fn display_pod(&self) -> String {
        match (&self.pod, &self.pod_ref.pod) {
            (Some(pod), _) => pod.clone(),
            (None, filar_core::PodSelector::Name(name)) => name.clone(),
            (None, filar_core::PodSelector::Labels(selector)) => selector.clone(),
        }
    }
}

/// A connection or namespace-discovery request consumed by the runner (#575).
#[derive(Debug, Clone)]
pub struct KubeConnectRequest {
    pub session_id: SessionId,
    pub target: filar_core::KubeCluster,
    pub namespace: Option<String>,
    pub connection_id: u64,
    pub discover: bool,
}

/// Kubernetes fleet discovery or restored-API binding queued for the runner.
#[derive(Debug, Clone)]
pub struct KubeFleetRequest {
    pub session_id: SessionId,
    pub connection_id: u64,
    pub operation: filar_core::FleetOperation,
    pub discover: bool,
    pub cancellation: CancellationToken,
}

/// Namespace chooser shown after selecting a cluster, or while discovery runs.
#[derive(Debug, Clone)]
pub struct KubeNamespaceSelect {
    pub session_id: SessionId,
    pub connection_id: u64,
    pub namespaces: Vec<String>,
    pub index: usize,
    pub loading: bool,
    /// Configured choices need a final connection; discovered ones reuse it.
    pub needs_connect: bool,
}

/// The main application state.
pub struct App {
    /// All open sessions (tabs). The first session is created on startup.
    pub sessions: Vec<Session>,
    /// Index of the currently active session in `sessions`.
    pub active: usize,
    /// Effective confirmation mode for the active tab: the tab's own mode
    /// ([`Session::confirm_mode`]) tightened by the matching [`tag_policies`]
    /// floor (#414). Shown in the status bar and handed to the agent's
    /// confirm gate.
    pub confirm_mode: CommandConfirmMode,
    /// Confirmation mode from config.toml — the baseline no tag policy can
    /// go below (#414).
    pub global_confirm_mode: CommandConfirmMode,
    /// Tag-bound confirmation policies from `[[tag_policies]]` (#414).
    pub tag_policies: Vec<filar_core::TagPolicy>,
    /// Set to true when the user wants to quit.
    pub should_quit: bool,
    /// Shared secret provider: $FILAR_SECRET_N → actual value.
    pub secrets: Arc<StaticSecretProvider>,
    /// Counter for `$FILAR_CHAT_PASSWORD_N` masking slots (#752). App-wide,
    /// like [`Self::secrets`], so two tabs never share a slot name.
    pub chat_password_counter: usize,
    /// Audit journal collector (#698): `Some` in the runner, `None` in
    /// tests and the GUI. The user's confirm/deny answers are fed to it
    /// from [`Self::respond_to_confirmation`].
    pub audit: Option<crate::audit::AuditHandle>,
    /// Read-only audit-journal viewer (#700), opened from the help
    /// overlay (F1, then A). `None` when closed.
    pub audit_view: Option<crate::audit_view::AuditViewer>,
    /// Channel sender for the viewer's load/export results. Set by the
    /// runner; `None` in tests, where the tasks run synchronously.
    pub audit_view_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::audit_view::AuditViewMsg>>,
    /// Directory the audit journal lives in (#700): the resolved `[audit]`
    /// path when enabled, else the OS default. `None` when unknown.
    pub audit_dir: Option<std::path::PathBuf>,
    /// Identifier of this process run for the audit journal (#700 review):
    /// the collector stamps every record with it and Ctrl+S scopes the
    /// session tail to it — tab ids alone repeat across runs. Set by the
    /// runner; `None` means no record can be attributed to this run.
    pub audit_run_id: Option<String>,
    /// Counter of viewer openings (#700 review): load/export results from
    /// an earlier opening are discarded, not applied to the current one.
    audit_view_generation: u64,
    /// Where fleet hosts' passwords are looked up on entry (#436): the OS
    /// credential store in the app, an in-memory store in tests. With a
    /// `[secret_provider]` chain (#694) the runner prefetches the chain
    /// into an in-memory store at start-up, so entry stays synchronous.
    pub credential_store: Arc<dyn filar_core::SecretProvider>,
    /// Pending SSH connection: (user, host, port) parsed from `!ssh user@host`.
    pub pending_ssh: Option<(String, String, u16)>,
    /// The session [`Self::pending_ssh`] was asked for in (#731 review): only
    /// its password entry answers it, whichever tab or pane has the keys.
    pub pending_ssh_session: Option<SessionId>,
    /// Pending SSH password entered by the user via Ctrl+P.
    pub pending_ssh_password: Option<String>,
    /// Cancellation token for an in-flight `!ssh`/F3-restore connection attempt,
    /// so a stale attempt can't overwrite a newer one.
    pub pending_ssh_cancel: Option<CancellationToken>,
    /// Join handle for the in-flight connection attempt, aborted when a newer
    /// attempt supersedes it so the connect is actually cancelled (not just
    /// its result discarded).
    pub pending_ssh_handle: Option<tokio::task::JoinHandle<()>>,
    /// Colour theme used by the UI renderer.
    pub theme: Theme,
    /// The whole terminal at the last frame (#730); empty before the first.
    pub frame_area: Rect,
    /// SessionIds of recently closed tabs — consumed by runner to teardown
    /// corresponding interactive backends.
    pub closed_ids: Vec<SessionId>,
    /// SessionIds of tabs whose interactive backend should be torn down by the
    /// runner without closing the tab (set by session restore when the tab was
    /// in Interactive mode).
    pub pending_term_teardown: Vec<SessionId>,
    /// SessionIds awaiting a cwd refresh from a live interactive PTY (Ctrl+T
    /// hide keeps the PTY; runner probes OSC 7 and `set_cwd` without teardown).
    pub pending_cwd_sync: Vec<SessionId>,
    /// SessionIds whose hidden PTY was just shown again: the runner types a
    /// `cd` there if the agent or `!` moved the tab cwd meanwhile (#493).
    pub pending_cwd_carry: Vec<SessionId>,
    /// SessionIds of new tabs awaiting a local executor from the runner.
    /// App signals the runner here; runner creates the executor asynchronously
    /// and stores it in its per-session map.
    pub pending_local_executors: Vec<SessionId>,
    /// The open split (#728): the tab it belongs to and its second pane.
    pub split: Option<split::SplitState>,
    /// Second panes awaiting an executor of their own from the runner (#729).
    pending_split_executors: Vec<split::PaneRequest>,
    /// The second pane whose first connection is still being made (#729).
    /// Ctrl+O in another tab neither supersedes nor settles it.
    split_connecting: Option<SessionId>,
    /// The second pane whose first connection is over but may still report.
    split_connected: Option<SessionId>,
    /// Panes whose first connection was superseded; the runner stops it.
    abandoned_panes: Vec<SessionId>,
    /// Whether the help overlay is currently visible.
    pub help_overlay_visible: bool,
    /// Scroll offset (in lines) for the help overlay.
    pub help_scroll: u16,
    /// Available LLM profiles (from config).
    pub profiles: Vec<filar_core::LlmProfile>,
    /// Default profile name when session doesn't specify one.
    pub default_profile_name: String,
    /// Validate that a profile's API key is available (None = ok, Some = error msg).
    pub key_checker: Option<Arc<dyn Fn(&filar_core::LlmProfile) -> Option<String> + Send + Sync>>,
    /// Named SSH targets from config, selectable via the Ctrl+O overlay.
    pub ssh_targets: Vec<filar_core::SshTarget>,
    /// Configured Kubernetes clusters, selectable via the Ctrl+O overlay (#575).
    pub kube_clusters: Vec<filar_core::KubeCluster>,
    /// Configured WinRM targets, selectable via the Ctrl+O overlay (#711).
    /// Their flat selection indices follow the host groups.
    pub winrm_targets: Vec<filar_core::WinrmTarget>,
    /// Configured network devices, selectable via the Ctrl+O overlay
    /// (#717). Their flat selection indices follow the WinRM targets.
    pub net_targets: Vec<filar_core::NetTarget>,
    /// `!enable` requested in the active network tab (#717); the runner
    /// takes it, looks the secret up and enters privileged mode.
    pub pending_net_enable: bool,
    /// Tabs that left a network device or a database for a cluster (#717
    /// review, #724): their sessions are closed by the runner.
    pending_net_releases: Vec<SessionId>,
    /// Configured databases, selectable via the Ctrl+O overlay (#724).
    /// Their flat selection indices follow the network targets.
    pub db_targets: Vec<filar_core::DbTarget>,
    /// Cluster connections and namespace discoveries awaiting the runner.
    pub pending_kube_connects: Vec<KubeConnectRequest>,
    /// Pod lists for the pod chooser, consumed by the runner (#565).
    pub pending_kube_pod_lists: Vec<pod_tab::KubePodListRequest>,
    /// Pod shell connections, consumed by the runner (#565).
    pub pending_kube_pod_connects: Vec<pod_tab::KubePodConnectRequest>,
    /// Pod and container chooser opened from a cluster tab (#565).
    pub kube_pod_select: Option<pod_tab::KubePodSelect>,
    /// A debug container waiting for the user's explicit yes (#576).
    pub debug_proposal: Option<pod_tab::DebugProposal>,
    /// Scroll of the debug-container confirmation text (#658) and, set by
    /// its render, the largest useful scroll (0 = the text fits).
    pub(crate) debug_scroll: usize,
    pub(crate) debug_scroll_max: usize,
    /// Approved debug containers, created by the runner (#576).
    pub pending_kube_debug_creates: Vec<pod_tab::DebugProposal>,
    /// Kubernetes fleet discoveries and restored connections awaiting the runner.
    pub pending_kube_fleets: Vec<KubeFleetRequest>,
    /// Namespace chooser for the active cluster tab, if any.
    pub kube_namespace_select: Option<KubeNamespaceSelect>,
    /// Monotonic id used to reject late results from abandoned connections.
    next_kube_connection_id: u64,
    /// Host groups from `[[host_groups]]`, listed in the Ctrl+O overlay as
    /// fleet entry points (#432).
    pub host_groups: Vec<filar_core::HostGroup>,
    /// The tab to return to when the fleet layer is left (#432).
    fleet_return: Option<SessionId>,
    /// Index of the last selection made in the Ctrl+O host-selection overlay.
    pub ctrl_o_selection: Option<usize>,
    /// Tags of a Ctrl+O target whose swap is still in flight (#414 review).
    ///
    /// While `Some`, [`sync_confirm_mode`](Self::sync_confirm_mode) folds
    /// these tags next to the active transport's: until `TransportChanged`
    /// lands, commands still run on the previous host, so a pending connect
    /// may tighten the mode but never release it. Cleared by
    /// [`settle_pending_swap`](Self::settle_pending_swap) once the attempt
    /// lands, dies, or is cancelled.
    pub ctrl_o_pending_tags: Option<Vec<String>>,
    /// Whether a delayed Ctrl+O connection is pending (runner picks this up).
    pub ctrl_o_needs_connect: bool,
    /// Cancellation token for an in-flight Ctrl+O connection attempt.
    pub ctrl_o_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Join handle for the in-flight Ctrl+O connection, aborted when a newer
    /// selection or session restore supersedes it.
    pub ctrl_o_handle: Option<tokio::task::JoinHandle<()>>,
    /// Pending Ctrl+O target that needs a password before connecting.
    pub ctrl_o_pending_target: Option<filar_core::SshTarget>,
    /// Session ID of the tab that initiated a password-needed connection.
    pub ctrl_o_pending_session_id: Option<SessionId>,
    /// Whether the host-selection overlay is visible.
    pub host_select_visible: bool,
    /// Cursor position in the host-selection overlay.
    pub host_select_index: usize,
    /// Substring filter typed in the host-selection overlay (#415): matches
    /// name, `user@host:port`, or tags, case-insensitively.
    pub host_select_query: String,
    /// Active tag filter in the host-selection overlay (#415), cycled with
    /// `Tab`. `None` = no tag filter.
    pub host_select_tag_filter: Option<String>,
    /// Whether the session-save progress overlay is visible (Ctrl+S).
    pub save_overlay_visible: bool,
    /// Save progress percentage (0-100).
    pub save_progress: u8,
    /// Error message if the last save failed.
    pub save_error: Option<String>,
    /// Whether an async save task is currently in flight.
    pub save_in_flight: bool,
    /// Channel sender for save progress events. Set by the runner (#235).
    pub save_tx: Option<tokio::sync::mpsc::UnboundedSender<SaveProgress>>,
    /// Directory where Ctrl+S session exports are written (`None` = CWD).
    pub save_dir: Option<std::path::PathBuf>,
    /// Whether Ctrl+S also generates a runbook (#401, `save_runbook`).
    pub runbook_enabled: bool,
    /// A command safety scorer is configured (#551): proposals show
    /// "rating…" until their `CommandScored` arrives.
    pub risk_scorer_on: bool,
    /// `(warn_below, danger_below)` for colouring safety ratings.
    pub risk_thresholds: (u8, u8),
    /// Runbook job armed by the save currently in flight, if any.
    pub runbook_armed: Option<RunbookArmed>,
    /// A runbook the overlay is asking about — "create one? y/n" (#481).
    /// Captured at Ctrl+S like an armed job; becomes `runbook_armed` on `y`,
    /// is dropped on `n`/Esc. The `.md` is written without waiting for it.
    pub runbook_offer: Option<RunbookArmed>,
    /// The `.md` name, once written while [`runbook_offer`](Self::runbook_offer)
    /// was still unanswered: a later `y` starts the runbook for that file.
    pub runbook_offer_md: Option<String>,
    /// Status of the current/last runbook, shown in the save overlay.
    pub runbook_state: Option<RunbookState>,
    /// Cancellation token for an in-flight runbook generation (Ctrl+Z).
    pub runbook_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Whether the session-selection overlay is visible (F3).
    pub session_select_visible: bool,
    /// Cursor position in the session-selection overlay.
    pub session_select_index: usize,
    /// Cached list of saved session metadata shown in the overlay.
    pub session_select_metas: Vec<SessionMeta>,
    /// Native path picker queued from Normal input (^⇧F / `/` at path start).
    pub pending_path_picker: Option<crate::path_picker::PathPickerKind>,
    /// File panels (Ctrl+G, #535); `Some` while they are open.
    pub file_panels: Option<crate::file_panels::FilePanels>,
    /// The host overlay is choosing the source of this panel instead of the
    /// tab's host (Ctrl+O inside the file panels, #535).
    pub host_select_for_panel: Option<crate::file_panels::Side>,
    /// Copies started from the file panels (#536) that are still running.
    /// A finished copy leaves at once (#545): its result is in the chat, so
    /// it does not hold the Ctrl+J panel or the `ops` counter.
    pub file_copies: Vec<crate::file_panels::FileCopy>,
    /// Number of the last copy started (`copy-N` stays unique).
    copy_counter: u64,
    /// Work for the runner about copies: start, cancel, overwrite answers.
    pub copy_requests: Vec<crate::file_panels::CopyRequest>,
    /// Aliases from `[[slash_aliases]]` that name a built-in command (#727),
    /// as palette rows; see [`App::set_slash_aliases`].
    pub slash_aliases: Vec<crate::slash::SlashItem>,
    /// `/runbook` or `/replay` asked for the picker (#726): once the runner
    /// opens it, it switches to the runbook list (and, for `/replay`, asks
    /// for the newest runbook's plan) — what Tab and Enter do by hand.
    pub(crate) pending_runbook_open: Option<slash_palette::RunbookOpen>,
    /// In-TUI path picker overlay (#351).
    pub path_picker_visible: bool,
    pub path_picker_kind: crate::path_picker::PathPickerKind,
    pub path_picker_dir: String,
    pub path_picker_entries: Vec<crate::path_picker::PathEntry>,
    pub path_picker_index: usize,
    pub path_picker_loading: bool,
    pub path_picker_error: Option<String>,
    pub path_picker_truncated: bool,
    /// Whether the picker is browsing a remote (POSIX) target (#359).
    pub path_picker_remote: bool,
    /// Bumped to request (re)load of `path_picker_dir` in the runner.
    pub path_picker_load_token: u64,
    /// What the picker lists: the target's files or the runbooks (#668).
    pub path_picker_source: runbook_replay::PickerSource,
    /// The runbooks source of the picker (#668).
    pub runbook_picker: runbook_replay::RunbookPickerState,
    /// A replay plan for the runner to extract (#668).
    pub pending_replay_plan: Option<runbook_replay::ReplayPlanRequest>,
    /// Stops the plan extraction in flight.
    pub replay_plan_cancel: Option<tokio_util::sync::CancellationToken>,
    /// The current plan request; older results are not shown.
    pub replay_plan_request_id: u64,
    /// The plan preview window, while open (#668).
    pub replay_preview: Option<runbook_replay::ReplayPreview>,
    /// Runbook replays in progress, by tab (#669).
    pub replay_runs: HashMap<SessionId, runbook_replay::ReplayRun>,
    /// Operations shown in the side panel, across all tabs (#431).
    /// Refreshed from the agent's background-job registry.
    pub operations: Vec<crate::ops::Operation>,
    /// When the ages in the side panel were last due for a redraw (#821).
    job_clock: Option<Instant>,
    /// The shared side panel (#431).
    pub side_panel: crate::side_panel::SidePanel,
}

/// Stable identifier for a session tab. Assigned once on creation, never
/// reused. Events carry this id so they can be dispatched to the originating
/// session even when the active tab changes or intermediate tabs close.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub(crate) u64);

/// Global counter for unique SessionIds. Atomic so it can be incremented
/// from any context (runner, UI) without locking.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

impl SessionId {
    fn next() -> Self {
        SessionId(NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Per-tab session state — everything that is independent per open tab.
pub struct Session {
    /// Stable session identifier (never reused).
    pub id: SessionId,
    /// `Some` for the fleet layer's session (#432): the one dialogue over a
    /// host group, kept apart from the tab row. Its composition is frozen at
    /// entry. A fleet session never gets an executor of its own.
    pub fleet: Option<filar_core::FleetOperation>,
    /// Each SSH fleet host's own credentials, resolved when the fleet was
    /// entered (#436). Kubernetes fleets use their configured ClusterApi instead.
    pub fleet_credentials: Option<filar_agent::fleet_creds::FleetCredentials>,
    /// Monotonic id of asynchronous Kubernetes discovery/API binding.
    pub fleet_connection_id: Option<u64>,
    /// Whether the last Kubernetes discovery/API binding failed and may be retried.
    pub(crate) kube_fleet_failed: bool,
    /// The last fleet operation's person-facing view (#438), shown in the
    /// side panel. Never part of `messages`: it carries host output.
    pub fleet_view: Option<filar_agent::fleet_view::FleetView>,
    /// How many hosts answered the last (or the running) fleet operation
    /// (#439), for the status bar. `None` before the first operation.
    pub fleet_status: Option<filar_agent::fleet_view::FleetStatus>,
    /// Hosts of a restored fleet's saved composition that no longer exist
    /// in the config (#442). Kept so a later save does not quietly forget
    /// them: the composition is the session's, not the config's.
    pub fleet_missing: Vec<String>,
    /// A restored fleet's composition exactly as it was saved (#442), in
    /// order, vanished hosts in their own places. What a later save writes,
    /// so neither membership nor order drifts across restore/save rounds.
    pub fleet_saved_targets: Option<Vec<filar_core::FleetTarget>>,
    /// The session file a restored fleet came from (#442). A later save
    /// writes back to it instead of a new file per run — otherwise each
    /// restore adds a copy, and the copies push older sessions out of the
    /// store's retention.
    pub fleet_saved_id: Option<String>,
    /// `Some(previous label)` while a Ctrl+O switch of this tab to another
    /// host is in flight (#433). Until the transport actually swaps, the tab
    /// still runs on its old executor, so nothing may be sent from it; on a
    /// failed or abandoned switch the label goes back to the previous one.
    pub connecting: Option<String>,
    /// Display name shown on the tab label.
    pub target_name: String,
    /// Chat history blocks: what the feed shows and what the model is sent.
    pub messages: Vec<ChatBlock>,
    /// Heads folded away by compaction, oldest first (#379).
    ///
    /// `messages` is deliberately one list for the feed and the model (#377),
    /// so compaction really does drop the head from it. These are the blocks it
    /// dropped, kept so the transcript and the saved session still hold the
    /// whole conversation. Append-only; the only writer is `apply_compaction`.
    pub folded_history: Vec<ChatBlock>,
    /// Current input text.
    pub input: String,
    /// The slash-command palette (#725), open while this tab's input line
    /// is a `/command` (the line is its query). Kept with the draft it
    /// belongs to, so a tab switch never turns another tab's draft into a
    /// command or the reverse (#803 review).
    pub slash_palette: Option<slash_palette::SlashPalette>,
    /// Cursor position in the input (char index, 0 = before first char).
    pub cursor_pos: usize,
    /// Current interaction mode.
    pub mode: AppMode,
    /// Scroll offset: 0 = bottom (latest), positive = scrolled up.
    pub scroll: usize,
    /// Pending confirmation request (when mode == Confirming).
    pub pending_confirm: Option<PendingConfirm>,
    /// Whether the agent task is currently running.
    pub agent_running: bool,
    /// Pending user input to be sent to the agent.
    pending_input: Option<String>,
    /// Interactive terminal model (when in interactive mode).
    pub terminal: Option<TerminalModel>,
    /// Pending terminal input bytes (from key events, to be written to PTY/SSH).
    pending_term_input: Option<Vec<u8>>,
    /// Flag: user pressed Ctrl+T to toggle between agent and interactive modes.
    pub toggle_interactive: bool,
    /// Counter for the next secret variable name.
    pub secret_counter: usize,
    /// A message that looked like it carries a password (#752), held back
    /// until the user answers the "turn it into a secret?" window.
    pub pending_chat_password: Option<PendingChatPassword>,
    /// Passwords this tab's user sent in the chat after declining the
    /// conversion (#752): `(slot name, value)`. Each is also a masking slot
    /// in [`App::secrets`], and a command containing one is flagged in the
    /// confirmation window.
    pub chat_passwords: Vec<(String, String)>,
    /// History of all user inputs (for Up/Down navigation).
    input_history: Vec<String>,
    /// Current position in history browsing (None = not browsing).
    history_pos: Option<usize>,
    /// Saved input when user starts browsing history.
    saved_input: String,
    /// Cached chat layout — avoids re-wrapping text on every frame.
    pub layout_cache: ChatLayoutCache,
    /// Revision counter — bumped on any mutation of `messages`.
    pub message_rev: u64,
    /// Status bar area (set during render, for hit-testing).
    pub status_bar_area: Rect,
    /// Help bar area (set during render, for hit-testing).
    pub help_bar_area: Rect,
    /// Actual chat area on screen (filled during render, for hit-testing).
    pub chat_area: Rect,
    /// Terminal grid area in interactive mode (filled during render).
    pub terminal_area: Rect,
    /// Actual input area on screen (filled during render, for hit-testing).
    pub input_area: Rect,
    /// Confirm button areas (filled later, for mouse click detection).
    pub confirm_button_areas: Vec<(Rect, bool)>,
    /// Whether the agent is currently streaming a text response.
    pub streaming: bool,
    /// Pending command proposal metadata from `CommandProposed`.
    pub pending_proposal: Option<(String, String, filar_core::ToolInvocation)>,
    /// Arbiter audit received before the confirmation dialog opens.
    pub pending_audit: Option<PendingAudit>,
    /// Spinner animation tick counter — incremented each render frame.
    pub tick: u64,
    /// Clickable help-bar zones: (rect, action) filled during render.
    pub helpbar_zones: Vec<(Rect, HelpAction)>,
    /// Input scroll offset (set during render when input exceeds 5 lines).
    pub input_scroll_offset: usize,
    /// Current text selection in the chat area (if any).
    pub selection: Option<Selection>,
    /// Toast notification: `(text, expiry)`.
    pub toast: Option<(String, Instant)>,
    /// Current mouse drag operation (if any).
    pub mouse_drag: Option<DragKind>,
    /// Area of the "↓ N new" indicator (set during render, for click detection).
    pub indicator_area: Rect,
    /// Currently selected confirm button: `false` = Deny (safe default), `true` = Approve.
    pub confirm_selected: bool,
    /// Button under mouse cursor during hover.
    pub hovered_button: Option<bool>,
    /// User-set collapse overrides: block index → is_collapsed.
    pub collapsed_overrides: HashMap<usize, bool>,
    /// Cancellation token for the currently running agent task.
    pub cancellation: Option<CancellationToken>,
    /// Timestamp of the last mouse-down in the chat area.
    last_click_time: Option<Instant>,
    /// Position of the last mouse-down in the chat area.
    last_click_pos: Option<(usize, usize)>,
    /// Current click count (1=single, 2=double, 3=triple).
    click_count: u8,
    /// Base text of the last forwarded log line (for dedup).
    last_log_text: Option<String>,
    /// Count of consecutive identical forwarded log lines (for `… xN`).
    last_log_count: usize,
    /// True when the agent is running in this session (even if not active).
    pub background_activity: bool,
    /// True when new output arrived since the user last viewed this tab.
    pub has_new: bool,
    /// True when a confirmation is pending (agent is waiting for user input).
    pub awaiting_confirmation: bool,
    /// SSH connection info for this tab (e.g. "user@host:port"). None = local.
    /// Set when `!ssh` succeeds for this tab. Used for display and system prompt.
    pub ssh_info: Option<String>,
    /// Selected Kubernetes cluster and namespace; mutually exclusive with SSH (#575).
    pub kube: Option<KubeTabState>,
    /// The WinRM target this tab runs on (#711); mutually exclusive with SSH
    /// and Kubernetes. Set when the runner has swapped in its executor.
    pub winrm: Option<WinrmTabState>,
    /// The network device this tab runs on (#717); mutually exclusive with
    /// SSH, Kubernetes and WinRM. Set when the runner has swapped it in.
    pub net: Option<NetTabState>,
    /// The database this tab runs on (#724); mutually exclusive with the
    /// other transports. Set when the runner has swapped it in.
    pub db: Option<DbTabState>,
    /// The SQL gate's trace of the latest proposal, with its proposal id
    /// (#724): the confirmation window of that proposal — and only that
    /// one — shows the class, target and tags with the SQL.
    pub sql_gate_trace: Option<(u64, String)>,
    /// The tab's executor was detached from a network device it left for a
    /// cluster (#717 review): it refuses commands until the tab connects
    /// elsewhere, so a restored local session must swap a local one in.
    pub executor_detached: bool,
    /// Last known working directory for the status bar (`None` = unknown).
    /// Local tabs start from the process cwd; SSH is filled from OSC 7,
    /// a POSIX `pwd` probe on Ctrl+T leave, or the SSH command marker `$PWD`.
    /// Agent↔interactive sync applies this value via `CommandExecutor::set_cwd`.
    pub cwd: Option<String>,
    /// Directory the interactive shell reported (OSC 7, prompt or probe)
    /// since the user last typed into it — where it waits at an empty
    /// prompt. `None` while a program may be running there, a line is
    /// half-typed, or before any report. Lets Ctrl+T carry an agent `cd` into a hidden terminal
    /// without typing into a running program (#493).
    pub pty_prompt_cwd: Option<String>,
    /// LLM profile selected via Ctrl+L. None = use App default.
    pub llm_profile: Option<String>,
    /// Cumulative input tokens consumed by this session.
    pub tokens_in: u64,
    /// Prompt tokens the provider reported for the **most recent** main-loop
    /// request.
    ///
    /// This is the measured size of the context that was actually sent, and it
    /// is the only correct trigger for compaction. `tokens_in` above sums every
    /// request in the session and would cross any threshold far too early.
    ///
    /// `None` until the first response carrying usage arrives — including right
    /// after a saved session is reopened, since the figure is not persisted.
    pub last_prompt_tokens: Option<u64>,
    /// Whether the "context is full" notice has already been shown for the
    /// current crossing of the threshold (reset when it drops back below).
    pub context_full_notice_shown: bool,
    /// Set when the history should be compacted before the next request, to
    /// the boundary index the head ends at. The runner performs the summary
    /// and hands it back; `None` means no compaction is due (#377).
    pub pending_compaction: Option<usize>,
    /// Set when a compaction was applied and the context has not been seen
    /// below the threshold since.
    ///
    /// A second compaction in that state cannot help: the history is already
    /// a summary plus the verbatim tail, so folding again would spend a
    /// request and a wait to remove almost nothing (#378).
    pub compacted_without_relief: bool,
    /// Set once the user has been told that compaction cannot shrink this
    /// session further, so the notice is not repeated on every turn.
    pub compaction_exhausted: bool,
    /// Bumped whenever the history is replaced wholesale or the run is
    /// cancelled — never on an append.
    ///
    /// A reactive compaction computes its boundary inside the runner, from a
    /// copy of the history, and only arms the session afterwards. Comparing
    /// lengths is not enough to tell whether that boundary still means
    /// anything: a restored session of the same length would pass, and cutting
    /// the new history at the old boundary would lose its tail. This counter
    /// gives the boundary an identity to be checked against (review of #390).
    pub history_epoch: u64,
    /// Cumulative output tokens generated for this session.
    pub tokens_out: u64,
    /// Cumulative cost in USD. Summed across all profiles.
    pub cost_usd: Option<f64>,
    /// Per-profile token consumption. Keyed by profile name.
    pub per_profile: HashMap<String, filar_core::ProfileUsage>,
    /// The last actually served model slug reported by the provider.
    pub last_served_model: Option<String>,
    /// Actually served model slug per profile. Keyed by profile name.
    pub model_per_profile: HashMap<String, String>,
    /// LLM profile active at the moment the last request was sent.
    /// Used to attribute the response to the correct profile even if the
    /// user pressed Ctrl+L before the response arrived.
    pub pending_llm_profile: Option<String>,
    /// Cumulative arbiter input tokens for this session.
    pub arbiter_tokens_in: u64,
    /// Cumulative arbiter output tokens for this session.
    pub arbiter_tokens_out: u64,
    /// Cumulative arbiter cost in USD.
    pub arbiter_cost_usd: Option<f64>,
    /// `proposal_id` of the pending proposal (#551).
    pub pending_proposal_id: Option<u64>,
    /// Safety ratings by `proposal_id` (#551).
    pub safety_scores: HashMap<u64, SafetyScore>,
    /// Command blocks that have a rating: message index → (`proposal_id`,
    /// command). The command is checked at render time, so a stale index
    /// after the history is replaced shows nothing rather than a wrong badge.
    pub block_proposals: HashMap<usize, (u64, String)>,
    /// The same links for blocks compaction folded away (#663): index into
    /// `folded_history` → (`proposal_id`, command). The feed no longer shows
    /// these blocks, but the export still does, with their ratings.
    pub folded_block_proposals: HashMap<usize, (u64, String)>,
    /// Safety ratings received in this session (for F1).
    pub risk_ratings: u64,
    /// Log queries per source in this session (#584, for F1).
    pub log_queries: std::collections::BTreeMap<String, u64>,
    /// Log query details by command block index (#584): the summary line
    /// and the raw lines behind the folded output. Not saved with a session.
    pub log_details: HashMap<usize, LogDetail>,
    /// Details of answered log queries waiting for their `CommandFinished`,
    /// matched by command; a few at most (bounded).
    pub pending_log_details: Vec<LogDetail>,
    /// Their cost in USD, when reported.
    pub risk_cost_usd: Option<f64>,
    /// Command confirmation mode for this tab (per-session, toggled via F2).
    pub confirm_mode: CommandConfirmMode,
    /// Previous confirm mode (to toggle back from Explain via F2).
    pub prev_confirm_mode: CommandConfirmMode,
    /// Fixed path for auto-transcript in Explain mode (set once on first entry).
    pub transcript_path: Option<std::path::PathBuf>,
    /// Whether a silent transcript save is currently in flight.
    pub transcript_saving: bool,
    /// Whether the transcript write error warning has been shown (show once).
    pub transcript_error_shown: bool,
}

impl App {
    /// Get a reference to the active session.
    pub fn active_session(&self) -> &Session {
        &self.sessions[self.active]
    }
    /// Get a mutable reference to the active session.
    pub fn active_session_mut(&mut self) -> &mut Session {
        &mut self.sessions[self.active]
    }

    /// Create a new app with the given target name and confirmation mode.
    pub fn new(target_name: String, confirm_mode: CommandConfirmMode) -> Self {
        let session = Session::new(target_name, confirm_mode);
        Self {
            sessions: vec![session],
            active: 0,
            confirm_mode,
            global_confirm_mode: confirm_mode,
            tag_policies: Vec::new(),
            should_quit: false,
            secrets: Arc::new(StaticSecretProvider::new()),
            chat_password_counter: 0,
            audit: None,
            credential_store: Arc::new(StaticSecretProvider::new()),
            pending_ssh: None,
            pending_ssh_session: None,
            pending_ssh_password: None,
            pending_ssh_cancel: None,
            pending_ssh_handle: None,
            theme: Theme::default_dark(),
            frame_area: Rect::default(),
            closed_ids: Vec::new(),
            host_groups: Vec::new(),
            fleet_return: None,
            pending_term_teardown: Vec::new(),
            pending_cwd_sync: Vec::new(),
            pending_cwd_carry: Vec::new(),
            pending_local_executors: Vec::new(),
            split: None,
            pending_split_executors: Vec::new(),
            split_connecting: None,
            split_connected: None,
            abandoned_panes: Vec::new(),
            help_overlay_visible: false,
            help_scroll: 0,
            profiles: Vec::new(),
            default_profile_name: String::new(),
            key_checker: None,
            ssh_targets: Vec::new(),
            kube_clusters: Vec::new(),
            winrm_targets: Vec::new(),
            net_targets: Vec::new(),
            pending_net_enable: false,
            pending_net_releases: Vec::new(),
            db_targets: Vec::new(),
            pending_kube_connects: Vec::new(),
            pending_kube_pod_lists: Vec::new(),
            pending_kube_pod_connects: Vec::new(),
            kube_pod_select: None,
            debug_proposal: None,
            debug_scroll: 0,
            debug_scroll_max: 0,
            pending_kube_debug_creates: Vec::new(),
            pending_kube_fleets: Vec::new(),
            kube_namespace_select: None,
            next_kube_connection_id: 1,
            ctrl_o_selection: None,
            ctrl_o_pending_tags: None,
            ctrl_o_needs_connect: false,
            ctrl_o_cancel: None,
            ctrl_o_handle: None,
            ctrl_o_pending_target: None,
            ctrl_o_pending_session_id: None,
            host_select_visible: false,
            host_select_index: 0,
            host_select_query: String::new(),
            host_select_tag_filter: None,
            save_overlay_visible: false,
            save_progress: 0,
            save_error: None,
            save_in_flight: false,
            save_tx: None,
            save_dir: None,
            audit_view: None,
            audit_view_tx: None,
            audit_dir: None,
            audit_run_id: None,
            audit_view_generation: 0,
            runbook_enabled: true,
            risk_scorer_on: false,
            risk_thresholds: (
                filar_core::DEFAULT_RISK_WARN_BELOW,
                filar_core::DEFAULT_RISK_DANGER_BELOW,
            ),
            runbook_armed: None,
            runbook_offer: None,
            runbook_offer_md: None,
            runbook_state: None,
            runbook_cancel: None,
            session_select_visible: false,
            session_select_index: 0,
            session_select_metas: Vec::new(),
            pending_path_picker: None,
            file_panels: None,
            host_select_for_panel: None,
            file_copies: Vec::new(),
            copy_counter: 0,
            copy_requests: Vec::new(),
            pending_runbook_open: None,
            slash_aliases: Vec::new(),
            path_picker_visible: false,
            path_picker_kind: crate::path_picker::PathPickerKind::File,
            path_picker_dir: String::new(),
            path_picker_entries: Vec::new(),
            path_picker_index: 0,
            path_picker_loading: false,
            path_picker_error: None,
            path_picker_truncated: false,
            path_picker_remote: false,
            path_picker_load_token: 0,
            path_picker_source: runbook_replay::PickerSource::Files,
            runbook_picker: runbook_replay::RunbookPickerState::default(),
            pending_replay_plan: None,
            replay_plan_cancel: None,
            replay_plan_request_id: 0,
            replay_preview: None,
            replay_runs: HashMap::new(),
            operations: Vec::new(),
            job_clock: None,
            side_panel: crate::side_panel::SidePanel::default(),
        }
    }

    /// Create a new session tab in local mode, inheriting target_name display.
    /// Signals the runner to create a new LocalExecutor for this tab via
    /// [`pending_local_executors`](Self::pending_local_executors).
    ///
    /// Always an ordinary tab — `Ctrl+N` inside the fleet leaves the fleet
    /// layer open in the background and does not start a second fleet (#432).
    pub fn new_tab(&mut self) {
        let name = format!("local-{}", self.tab_indices().len() + 1);
        // Inherit the active tab's own mode (not the policy-clamped mirror),
        // so the new local tab starts from the user's choice (#414).
        let session = Session::new(name, self.sessions[self.active].confirm_mode);
        self.pending_local_executors.push(session.id);
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        self.sync_confirm_mode();
    }

    /// Close the active tab. If it's the last tab, set should_quit.
    /// Pushes the closed session's SessionId into `closed_ids` so the
    /// runner can teardown its interactive backend (PTY/reader task).
    ///
    /// In the fleet layer this closes the fleet, not a tab (#432).
    pub fn close_tab(&mut self) {
        if self.in_fleet() {
            self.exit_fleet();
            return;
        }
        // The second pane closes alone; the first closes with its tab (#728).
        if let Some(split) = self.active_split().copied() {
            let pane_focused = split.second == self.sessions[self.active].id;
            self.close_split();
            if pane_focused {
                return;
            }
        }
        if self.tab_indices().len() <= 1 {
            self.save_transcript_silent();
            self.should_quit = true;
            return;
        }
        // Final transcript save before closing the tab.
        self.save_transcript_silent();
        let sid = self.sessions[self.active].id;
        // Cancel the agent task for the tab being closed so leftover
        // events don't land on the next active session.
        if let Some(ref token) = self.sessions[self.active].cancellation {
            token.cancel();
        }
        let closed = self.active;
        // An unanswered command is denied, not left waiting.
        if let Some(mut confirm) = self.sessions[closed].pending_confirm.take() {
            confirm.reply(false);
        }
        self.forget_connection_requests(sid);
        self.sessions.remove(closed);
        // A replay on the closed tab ends with it (#669 review).
        self.replay_runs.remove(&sid);
        // Land on the neighbouring ordinary tab, never on the fleet session.
        let tabs = self.tab_indices();
        self.active = tabs
            .iter()
            .copied()
            .find(|&i| i >= closed)
            .or_else(|| tabs.last().copied())
            .map_or(0, |i| self.focused_session_of_tab(i));
        self.sync_confirm_mode();
        self.closed_ids.push(sid);
    }

    /// Make `profiles[idx]` this tab's LLM profile and say so, with the key
    /// check's warning if any — Ctrl+L and `/profile` (#726).
    pub(crate) fn switch_llm_profile(&mut self, idx: usize) {
        let Some(profile) = self.profiles.get(idx) else {
            return;
        };
        let switched_name = profile.name.clone();
        let msg = if let Some(ref checker) = self.key_checker {
            match checker(profile) {
                None => format!("Switched to LLM profile: {}", switched_name),
                Some(err) => format!("Switched to profile: {}. ⚠️ {}", switched_name, err),
            }
        } else {
            format!("Switched to LLM profile: {}", switched_name)
        };
        self.llm_profile = Some(switched_name);
        self.push_message(ChatBlock::System(msg));
    }

    /// Toggle Explain (safe mode) for the active tab via F2.
    ///
    /// Switches between `Explain` and the previous mode. If a confirmation
    /// is pending, it is aborted (sent `false`) so the toggle doesn't block.
    pub fn toggle_explain_mode(&mut self) {
        let was_explain = self.sessions[self.active].confirm_mode == CommandConfirmMode::Explain;
        {
            let session = &mut self.sessions[self.active];
            if session.confirm_mode == CommandConfirmMode::Explain {
                session.confirm_mode = session.prev_confirm_mode;
            } else {
                session.prev_confirm_mode = session.confirm_mode;
                session.confirm_mode = CommandConfirmMode::Explain;
            }
        }
        // Sync App-level mirror (with the tag-policy floor applied).
        self.sync_confirm_mode();

        // Abort pending confirmation if any — toggle must not block.
        if let Some(mut confirm) = self.pending_confirm.take() {
            confirm.reply(false);
            // The mode switch cancels the command rather than denying it
            // (#698 review): journal it as a user cancellation, not a denial.
            if let Some(audit) = &self.audit {
                audit.send(crate::audit::AuditInput::Decision {
                    session_id: self.sessions[self.active].id.0.to_string(),
                    command: confirm.command.clone(),
                    approved: false,
                    mode_switch: true,
                });
            }
            self.mode = AppMode::Thinking;
            self.awaiting_confirmation = false;
            self.confirm_button_areas.clear();
            self.hovered_button = None;
            self.push_message(ChatBlock::System(
                "Command cancelled: confirm mode switched".into(),
            ));
        }

        // Transcript handling.
        if !was_explain {
            // Entering Explain mode — create transcript path if not yet set.
            let messages = self.messages.clone();
            let dir_name = self.session_export_dir(self.active);
            let base_dir = self.export_base_dir();
            let session = &mut self.sessions[self.active];
            if session.transcript_path.is_none() {
                let filename =
                    transcript_filename(&session.target_name, &session.ssh_info, &messages);
                // Inside the per-target folder (#400) — the group's folder in
                // the fleet (#441); the file stays there even if the tab's
                // host changes mid-session.
                let path = base_dir.join(&dir_name).join(&filename);
                session.transcript_path = Some(path.clone());
                session.transcript_error_shown = false;
                self.push_message(ChatBlock::System(format!(
                    "Safe mode (Explain) activated. Transcript: {}",
                    path.display()
                )));
            }
        } else {
            // Exiting Explain mode — push deactivation message BEFORE the
            // final save so it appears in the transcript, then clear path
            // so the next F2 entry creates a new file.
            self.push_message(ChatBlock::System("Safe mode (Explain) deactivated".into()));
            self.save_transcript_silent();
            self.sessions[self.active].transcript_path = None;
            self.sessions[self.active].transcript_error_shown = false;
        }
    }

    /// Take and clear the list of closed session IDs (for runner to process).
    pub fn take_closed_ids(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.closed_ids)
    }

    /// Take and clear the list of tabs awaiting interactive-backend teardown.
    pub fn take_pending_term_teardown(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.pending_term_teardown)
    }

    /// Take and clear tabs awaiting OSC 7 / executor cwd sync (PTY kept alive).
    /// Deduplicates so repeated hide before the runner drains still sync once.
    pub fn take_pending_cwd_sync(&mut self) -> Vec<SessionId> {
        let mut v = std::mem::take(&mut self.pending_cwd_sync);
        v.sort_by_key(|id| id.0);
        v.dedup();
        v
    }

    /// Take and clear tabs whose hidden PTY was shown again (#493).
    pub fn take_pending_cwd_carry(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.pending_cwd_carry)
    }

    /// Take and clear the list of sessions awaiting a local executor (for runner to process).
    pub fn take_pending_local_executors(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.pending_local_executors)
    }

    /// Take cluster connection/discovery work queued by selection or restore.
    pub fn take_pending_kube_connects(&mut self) -> Vec<KubeConnectRequest> {
        std::mem::take(&mut self.pending_kube_connects)
    }

    /// Take Kubernetes fleet discovery and restore work queued for the runner.
    pub fn take_pending_kube_fleets(&mut self) -> Vec<KubeFleetRequest> {
        std::mem::take(&mut self.pending_kube_fleets)
    }

    /// Switch to the previous tab (wraps around). Ordinary tabs only: from
    /// the fleet layer this leaves the fleet for the tab it was entered from.
    pub fn prev_tab(&mut self) {
        self.step_tab(-1);
    }

    /// Switch to the next tab (wraps around). Ordinary tabs only: from the
    /// fleet layer this leaves the fleet for the tab it was entered from.
    pub fn next_tab(&mut self) {
        self.step_tab(1);
    }

    fn step_tab(&mut self, delta: isize) {
        if self.in_fleet() {
            self.leave_fleet_view();
            return;
        }
        let tabs = self.tab_indices();
        let current = self.active_tab_index();
        let Some(pos) = tabs.iter().position(|&i| i == current) else {
            return;
        };
        let len = tabs.len() as isize;
        let target = tabs[(pos as isize + delta).rem_euclid(len) as usize];
        let target = self.focused_session_of_tab(target);
        self.sessions[target].has_new = false;
        self.active = target;
        self.sync_confirm_mode();
    }

    /// Switch to tab at index (1-based from user, clamped). Numbers count
    /// ordinary tabs only — the fleet layer is not a numbered tab (#432).
    pub fn switch_to_tab(&mut self, index: usize) {
        let tabs = self.tab_indices();
        let Some(&idx) = tabs.get(index.saturating_sub(1).min(tabs.len().saturating_sub(1))) else {
            return;
        };
        let idx = self.focused_session_of_tab(idx);
        if idx != self.active {
            // Clear "has new" flag on the tab being switched to.
            self.sessions[idx].has_new = false;
        }
        self.active = idx;
        self.sync_confirm_mode();
    }

    /// Find the index of a session by its stable id.
    pub fn find_session_idx(&self, id: SessionId) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == id)
    }
}

// App delegates per-session field access to the active session via Deref.
// This avoids touching ~300+ field references in the existing code while
// enabling multi-session support through self.sessions + self.active.
impl Deref for App {
    type Target = Session;
    fn deref(&self) -> &Self::Target {
        &self.sessions[self.active]
    }
}
impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sessions[self.active]
    }
}

impl Session {
    pub fn new(target_name: String, confirm_mode: CommandConfirmMode) -> Self {
        let name = target_name.clone();
        Self {
            id: SessionId::next(),
            target_name,
            folded_history: Vec::new(),
            messages: vec![ChatBlock::System(format!("Connected to: {name}"))],
            input: String::new(),
            slash_palette: None,
            cursor_pos: 0,
            mode: AppMode::Normal,
            scroll: 0,
            pending_confirm: None,
            agent_running: false,
            pending_input: None,
            terminal: None,
            pending_term_input: None,
            toggle_interactive: false,
            secret_counter: 0,
            pending_chat_password: None,
            chat_passwords: Vec::new(),
            input_history: Vec::new(),
            history_pos: None,
            saved_input: String::new(),
            layout_cache: ChatLayoutCache::new(),
            message_rev: 0,
            status_bar_area: Rect::default(),
            help_bar_area: Rect::default(),
            chat_area: Rect::default(),
            terminal_area: Rect::default(),
            input_area: Rect::default(),
            confirm_button_areas: Vec::new(),
            mouse_drag: None,
            indicator_area: Rect::default(),
            confirm_selected: false,
            hovered_button: None,
            collapsed_overrides: HashMap::new(),
            cancellation: None,
            streaming: false,
            pending_proposal: None,
            pending_audit: None,
            tick: 0,
            helpbar_zones: Vec::new(),
            input_scroll_offset: 0,
            selection: None,
            toast: None,
            last_click_time: None,
            last_click_pos: None,
            click_count: 0,
            last_log_text: None,
            last_log_count: 0,
            background_activity: false,
            has_new: false,
            awaiting_confirmation: false,
            ssh_info: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
            sql_gate_trace: None,
            executor_detached: false,
            cwd: local_cwd(),
            pty_prompt_cwd: None,
            llm_profile: None,
            tokens_in: 0,
            last_prompt_tokens: None,
            context_full_notice_shown: false,
            pending_compaction: None,
            history_epoch: 0,
            compacted_without_relief: false,
            compaction_exhausted: false,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            pending_llm_profile: None,
            arbiter_tokens_in: 0,
            arbiter_tokens_out: 0,
            arbiter_cost_usd: None,
            pending_proposal_id: None,
            safety_scores: HashMap::new(),
            block_proposals: HashMap::new(),
            folded_block_proposals: HashMap::new(),
            risk_ratings: 0,
            risk_cost_usd: None,
            log_queries: std::collections::BTreeMap::new(),
            log_details: HashMap::new(),
            pending_log_details: Vec::new(),
            confirm_mode,
            prev_confirm_mode: CommandConfirmMode::Allowlist,
            transcript_path: None,
            transcript_saving: false,
            transcript_error_shown: false,
            fleet: None,
            fleet_credentials: None,
            fleet_connection_id: None,
            kube_fleet_failed: false,
            fleet_view: None,
            fleet_status: None,
            fleet_missing: Vec::new(),
            fleet_saved_targets: None,
            fleet_saved_id: None,
            connecting: None,
        }
    }

    /// Status-bar location: local `name pwd`; SSH `alias host pwd`.
    ///
    /// Alias falls back to empty (host + pwd only) when `target_name` is just
    /// the raw `user@host` ssh_info. Missing cwd omits the path.
    pub fn status_target(&self) -> String {
        self.status_target_with_tags(None)
    }

    /// Status-bar location with an optional pre-rendered tags segment (#413):
    /// SSH `alias host [tags] pwd`. The segment is measured by the caller
    /// (see [`App::format_tags_segment`]) — an empty string renders as if
    /// there were no tags.
    pub fn status_target_with_tags(&self, tags_segment: Option<&str>) -> String {
        let pwd = self
            .cwd
            .as_deref()
            .map(|p| truncate_pwd(p, 24))
            .unwrap_or_default();
        let tags = tags_segment.unwrap_or("");
        match self.ssh_info.as_deref().and_then(parse_ssh_info) {
            Some((_, host, _)) => {
                let alias = self.alias_for_status();
                let mut out = String::new();
                if !alias.is_empty() {
                    out.push_str(&alias);
                    out.push(' ');
                }
                out.push_str(&host);
                if !tags.is_empty() {
                    out.push(' ');
                    out.push_str(tags);
                }
                if !pwd.is_empty() {
                    out.push(' ');
                    out.push_str(&pwd);
                }
                out
            }
            None => {
                if pwd.is_empty() {
                    self.target_name.clone()
                } else {
                    format!("{} {pwd}", self.target_name)
                }
            }
        }
    }

    /// Distinct alias for the status bar, or empty if `target_name` duplicates ssh_info.
    fn alias_for_status(&self) -> String {
        let name = self.target_name.trim();
        if name.is_empty() {
            return String::new();
        }
        if let Some(info) = &self.ssh_info {
            if name == info {
                return String::new();
            }
            if let Some(no_port) = info.strip_suffix(":22") {
                if name == no_port {
                    return String::new();
                }
            }
            // Raw user@host is not an alias.
            if name.contains('@') && !name.starts_with('~') {
                return String::new();
            }
        }
        name.to_string()
    }

    /// Format the tab label: `local-N` for local sessions, `user@host` for
    /// remote (port omitted when it is 22), `cluster/namespace` for a
    /// Kubernetes cluster tab (#617) and the pod for a pod tab. Two tabs can
    /// still share a label; [`App::tab_labels`] tells them apart.
    pub fn tab_label(&self, _index: usize) -> String {
        match &self.ssh_info {
            Some(info) => {
                if let Some(host) = info.strip_suffix(":22") {
                    host.to_string()
                } else {
                    info.clone()
                }
            }
            None => match &self.kube {
                Some(kube) if kube.pod.is_none() => {
                    match kube.namespace.as_deref().or(kube.target.default_namespace.as_deref()) {
                        Some(namespace) => format!("{}/{namespace}", kube.target.name),
                        None => kube.target.name.clone(),
                    }
                }
                _ => self.target_name.clone(),
            },
        }
    }

    /// Reference to the input history (for persistence).
    pub fn input_history(&self) -> &[String] {
        &self.input_history
    }

    /// The composition to persist for a fleet session (#442): for a
    /// restored fleet, the saved list verbatim — vanished hosts included, in
    /// their places; otherwise the frozen members in order. `None` for an
    /// ordinary tab.
    pub fn fleet_snapshot(&self) -> Option<filar_core::FleetSnapshot> {
        let op = self.fleet.as_ref()?;
        let targets = match &self.fleet_saved_targets {
            Some(saved) => saved.clone(),
            None => op.members().iter().map(|m| m.target().clone()).collect(),
        };
        Some(filar_core::FleetSnapshot {
            group: op.group_name().to_string(),
            targets,
        })
    }
}

/// Widest tab label in columns (#617); a longer one ends in `…`.
pub const MAX_TAB_LABEL_WIDTH: usize = 32;

/// Cut `label` to `max` display columns, ending in `…` when cut.
fn truncate_label(label: &str, max: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if label.width() <= max {
        return label.to_string();
    }
    let mut out = String::new();
    let mut width = 0;
    for c in label.chars() {
        let w = c.width().unwrap_or(0);
        if width + w + 1 > max {
            break;
        }
        out.push(c);
        width += w;
    }
    out.push('\u{2026}');
    out
}

// ── Session-save helpers (Ctrl+S, #234) ──────────────────────────────

/// Progress event sent from the background save task to the runner.
#[derive(Debug)]
pub enum SaveProgress {
    Started,
    Writing,
    Done(String),  // display path relative to the export root (`folder/file.md`, #400)
    Error(String), // error message
    /// Silent transcript save completed. `None` = success, `Some` = error.
    TranscriptDone(SessionId, Option<String>),
    /// Runbook generation finished (#401). `outcome` is the runbook's path
    /// relative to the export root on success, or the reason to show in the
    /// feed. `usage` is charged either way — the call was billed.
    RunbookDone {
        sid: SessionId,
        outcome: std::result::Result<String, String>,
        usage: Option<filar_agent::TokenUsage>,
        profile: String,
    },
    /// The runbook task stopped on the cancellation token (#401): no file
    /// was written and nothing more is being paid for. Sent by the task
    /// itself, so the note reaches the session the job started from even
    /// after the user has moved to another tab.
    RunbookCancelled {
        sid: SessionId,
    },
    /// The user answered `y` to the runbook question after the `.md` named
    /// here was already written (#481): start the armed job for it now.
    RunbookRequested(String),
}

/// A runbook job armed by an explicit Ctrl+S, handed to the runner when the
/// `.md` has been written (#401).
///
/// Only [`App::start_save`] creates one, and it does so before the save task
/// is spawned: everything the generation needs — the transcript snapshot, the
/// folder, the profile — is captured from the state the export was made from,
/// so the runbook and the `.md` can never describe different sessions. A
/// failure of the export itself drops the job ([`SaveProgress::Error`]).
pub struct RunbookArmed {
    /// Tab the export belongs to — its feed gets the outcome.
    pub session_id: SessionId,
    /// Folder the `.md` was written into; the runbook lands beside it.
    pub target_dir: std::path::PathBuf,
    /// The same session snapshot the `.md` was written from.
    pub messages: Vec<ChatBlock>,
    /// Safety ratings of `messages`' command blocks (#663): the transcript
    /// the model is sent carries them, as the `.md` does.
    pub safety: ExportSafety,
    /// Session / SSH labels for the transcript header.
    pub session_name: String,
    pub ssh_info: Option<String>,
    /// The LLM profile the user was on when Ctrl+S was pressed.
    pub profile: String,
    /// `Some` for a fleet session (#443): the runbook is a procedure for the
    /// group, and these host names, addresses and accounts are scrubbed from
    /// what the model is sent and from what it writes.
    pub fleet: Option<filar_agent::FleetIdentifiers>,
}

/// State of the runbook that accompanies a Ctrl+S export, shown in the save
/// overlay and announced in the feed (#401).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunbookState {
    /// The LLM call is in flight.
    Generating,
    /// `{stem}.runbook.md` is on disk.
    Saved,
    /// The session had no executed commands — nothing to fold into a
    /// procedure, and no call was made.
    Skipped,
    /// The user cancelled with Ctrl+Z; the `.md` is untouched.
    Cancelled,
    /// The call or the write failed; the `.md` is untouched.
    Failed,
}

/// Whether a transcript holds an approved, executed command — the only
/// thing a runbook can be folded from (#401).
fn has_executed_commands(messages: &[ChatBlock]) -> bool {
    messages
        .iter()
        .any(|b| matches!(b, ChatBlock::Command { approved: true, .. }))
}

/// Convert a Unix timestamp (seconds) to broken-down UTC time.
/// Minimal implementation — avoids pulling in `chrono`.
fn unix_to_ymdhms(secs: u64) -> (u32, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3600) as u32;
    let min = ((rem % 3600) / 60) as u32;
    let sec = (rem % 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y } as u32;

    (year, m, d, hour, min, sec)
}

/// Current UTC timestamp formatted as `YYYY-MM-DD.HHMMSS`.
fn format_now_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (year, month, day, hour, min, sec) = unix_to_ymdhms(secs);
    format!("{year:04}-{month:02}-{day:02}.{hour:02}{min:02}{sec:02}")
}

/// Characters illegal in Windows filenames (also unsafe on POSIX paths).
fn is_filename_hostile(ch: char) -> bool {
    matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

/// Slugify a string for use in a filename: keep Unicode letters/digits and
/// `._-`, replace other chars with `-`, limit length to `max` (#358).
fn slugify_max(s: &str, max: usize) -> String {
    let mut result = String::new();
    let mut prev_dash = false;
    for ch in s.chars() {
        if !is_filename_hostile(ch) && (ch.is_alphanumeric() || ch == '.' || ch == '_' || ch == '-')
        {
            result.push(ch);
            prev_dash = ch == '-';
        } else if !prev_dash {
            result.push('-');
            prev_dash = true;
        }
    }
    result.trim_matches('-').chars().take(max).collect()
}

/// Slugify a string for use in a filename (max 80 chars).
fn slugify(s: &str) -> String {
    slugify_max(s, 80)
}

/// Folder for local (non-SSH) tabs inside the export directory (#400).
const LOCAL_EXPORT_DIR: &str = "local";

/// Folder name used when sanitization leaves nothing usable (#400).
const FALLBACK_EXPORT_DIR: &str = "target";

/// Whether `stem` is a Windows-reserved device name (`CON`, `COM1`, …).
///
/// Reserved with or without an extension (`CON.txt` is equally unusable), so
/// the caller passes the part before the first dot. Case-insensitive: NTFS
/// does not distinguish `nul` from `NUL`.
fn is_windows_reserved_name(stem: &str) -> bool {
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitize a target display name into a single directory-name component
/// for the per-target export folder (#400).
///
/// Stricter than [`slugify_max`] on purpose: the result becomes a path
/// segment, not a filename. `.` and `..` would walk out of `save_dir`;
/// trailing dots and spaces are unusable as directory names on NTFS; the
/// reserved Windows device names cannot be created at all. A slug of only
/// dots or symbols trims away to nothing and falls back to
/// [`FALLBACK_EXPORT_DIR`].
fn sanitize_dir_segment(name: &str) -> String {
    let slug = slugify_max(name, 80);
    // `.` and `..` are nothing but trailing dots, so the trim rejects them
    // whole — and, with the fallback below, no all-dots name can survive.
    let trimmed = slug.trim_end_matches(|c| c == '.' || c == ' ');
    let mut cleaned = if trimmed.is_empty() {
        FALLBACK_EXPORT_DIR.to_string()
    } else {
        trimmed.to_string()
    };
    if is_windows_reserved_name(cleaned.split('.').next().unwrap_or("")) {
        // `CON` → `CON_`, `lpt9.log` → `lpt9_.log`: Windows resolves a device
        // name by the part before the first dot, so the `_` must break that
        // stem — a trailing `lpt9.log_` would still hit the `lpt9` device.
        let stem_end = cleaned.find('.').unwrap_or(cleaned.len());
        cleaned.insert(stem_end, '_');
    }
    cleaned
}

/// Name of the export subfolder for a session (#400): `local` for local tabs
/// (`ssh_info == None`), otherwise the sanitized display name of the target —
/// its alias, or `SSH{n}` for an unnamed launcher slot.
///
/// Resolved from the session state *at save time*, so a tab that reconnected
/// elsewhere exports to the folder of the host it is on now.
fn export_dir_name(target_name: &str, ssh_info: &Option<String>) -> String {
    if ssh_info.is_none() {
        LOCAL_EXPORT_DIR.to_string()
    } else {
        sanitize_dir_segment(target_name)
    }
}

/// Export subfolder of the fleet layer (#441): the group's name, through the
/// same sanitizer as a target's alias. The name comes from `config.toml`, so
/// it is user input that ends up in a path.
fn fleet_export_dir_name(group_name: &str) -> String {
    sanitize_dir_segment(group_name)
}

/// Escape a value for one cell of a Markdown table: a `|` would open a new
/// column and a newline a new row, so neither may pass through raw.
fn markdown_cell(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace(['\r', '\n'], " ")
}

/// The fleet section of a fleet session's export (#441): every member of
/// the composition frozen at entry, each with where it stands after the
/// last operation.
///
/// Every member gets a row — a host that could not be reached, was skipped
/// or does not apply is named with that state, never left out: a summary
/// that silently drops the silent hosts lies about the fleet. Host output is
/// not in it: the file is one summary, not a folder of per-host answers.
fn fleet_summary_markdown(
    group_name: &str,
    members: &[String],
    skipped: &[(String, String)],
    gone: &[bool],
    view: Option<&filar_agent::fleet_view::FleetView>,
    status: Option<&filar_agent::fleet_view::FleetStatus>,
) -> String {
    use filar_agent::fleet_view::GroupRole;

    let mut out = format!(
        "\n---\n\n## Fleet: {}\n\n{} host(s), composition fixed at entry.\n\n",
        markdown_cell(group_name),
        members.len()
    );
    match view {
        Some(view) => {
            out.push_str(&format!(
                "Last operation: `{}`  \n{}\n\n",
                view.command.replace('`', "'").replace(['\r', '\n'], " "),
                markdown_cell(&view.headline)
            ));
            // A canary write (#705): its stage-1 verdict, before the table.
            if let Some(canary) = &view.canary {
                out.push_str(&format!(
                    "Canary write: {}\n\n",
                    markdown_cell(&canary.headline())
                ));
            }
        }
        // A status without a view means an operation was started: saying no
        // command ran would be false — the note below says what happened.
        None if status.is_some() => {}
        None => out.push_str("No command has been run on the fleet yet.\n\n"),
    }
    // A later operation that is still running — or was cancelled and has not
    // handed back its view yet (#437) — makes the view above an earlier
    // one's. Said outright rather than passed off as the latest state.
    // Raised in review.
    // Three cases, three sentences (review): no view at all means no
    // operation has reported; a view of an earlier operation is that
    // earlier one's states; a view of this very operation, still running,
    // may be incomplete.
    if let Some(status) = status {
        let note = match view {
            None if status.running => Some("no operation has reported its states yet"),
            // Finished without a view: the fan-out could not start, so no
            // host has a state to report (review).
            None => {
                out.push_str(&format!(
                    "Operation {} ended without reporting any host's state.\n\n",
                    status.operation
                ));
                None
            }
            Some(view) if view.operation != status.operation => {
                Some("the states below are from the operation before it")
            }
            Some(_) if status.running => Some("the states below may be incomplete"),
            Some(_) => None,
        };
        if let Some(note) = note {
            out.push_str(&format!(
                "Operation {} had not finished when this was saved: {note}.\n\n",
                status.operation
            ));
        }
    }
    out.push_str("| Host | State |\n|---|---|\n");
    for (index, member) in members.iter().enumerate() {
        let from_view = view.and_then(|view| {
            // The canary of a write (#705) ran in stage 1, not in the
            // comparison: its own verdict, not "skipped".
            if let Some(canary) = view.canary.as_ref().filter(|c| &c.host == member) {
                return Some(canary.state_cell());
            }
            view.groups
                .iter()
                .find(|group| group.hosts.iter().any(|host| host == member))
                .map(|group| match group.role {
                    GroupRole::Baseline => "ok".to_string(),
                    GroupRole::Differs | GroupRole::Split => "differs".to_string(),
                })
                .or_else(|| {
                    view.dropped
                        .iter()
                        .find(|dropped| &dropped.host == member)
                        .map(|dropped| dropped.state.label().to_string())
                })
        });
        // A restored fleet's host the config no longer has (#442): named,
        // never left out — it was never asked, and not for want of a key.
        let from_view = if gone.get(index).copied().unwrap_or(false) {
            Some("no longer in config".to_string())
        } else {
            from_view
        };
        let state =
            from_view.unwrap_or_else(|| match skipped.iter().find(|(host, _)| host == member) {
                Some((_, why)) => format!("skipped ({why})"),
                None => "not asked yet".to_string(),
            });
        out.push_str(&format!(
            "| {} | {} |\n",
            markdown_cell(member),
            markdown_cell(&state)
        ));
    }
    out
}

/// Short hash for emoji-only / symbol-only topics (#358).
/// Deterministic within a single process (DefaultHasher is not cross-version stable).
fn topic_hash_slug(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("msg-{:08x}", hasher.finish() as u32)
}

/// Short topic slug from the first user message (same source as launcher preview).
///
/// Returns `None` only when there is no user text — callers omit the segment so
/// the filename stays `{host}.{ts}.md` without an empty `..` gap (#343).
/// Non-ASCII letters are kept (#358). If a user message exists but sanitization
/// leaves nothing (emoji-only), falls back to `msg-<hash>`.
fn topic_slug_from_messages(messages: &[ChatBlock]) -> Option<String> {
    let text = messages.iter().find_map(|b| match b {
        ChatBlock::User(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
        _ => None,
    })?;
    let slug = slugify_max(text, 40);
    if slug.is_empty() {
        Some(topic_hash_slug(text))
    } else {
        Some(slug)
    }
}

/// Shared stem for Markdown exports: `{host}.{topic?}.{date}.{time}`.
fn export_filename_stem(
    session_name: &str,
    ssh_info: &Option<String>,
    messages: &[ChatBlock],
) -> String {
    let base = ssh_info.as_deref().unwrap_or(session_name);
    let host = slugify(base);
    let ts = format_now_utc();
    match topic_slug_from_messages(messages) {
        Some(topic) => format!("{host}.{topic}.{ts}"),
        None => format!("{host}.{ts}"),
    }
}

/// Explain-mode transcript filename (`{stem}.md`). Overwritten on each silent save.
fn transcript_filename(
    session_name: &str,
    ssh_info: &Option<String>,
    messages: &[ChatBlock],
) -> String {
    format!(
        "{}.md",
        export_filename_stem(session_name, ssh_info, messages)
    )
}

/// Generate a Ctrl+S save filename: `{host}.{topic?}.{date}.{time}.md`,
/// avoiding collisions within `base_dir`. Topic comes from the first user
/// message (launcher-style preview). Async for non-blocking existence checks.
async fn generate_save_filename(
    session_name: &str,
    ssh_info: &Option<String>,
    messages: &[ChatBlock],
    base_dir: &std::path::Path,
) -> String {
    let stem = export_filename_stem(session_name, ssh_info, messages);
    let mut name = format!("{stem}.md");
    // Avoid overwriting: append -1, -2, … if file already exists.
    if tokio::fs::try_exists(base_dir.join(&name))
        .await
        .unwrap_or(false)
    {
        for n in 1u32..1000 {
            let alt = format!("{stem}-{n}.md");
            if !tokio::fs::try_exists(base_dir.join(&alt))
                .await
                .unwrap_or(false)
            {
                name = alt;
                break;
            }
        }
        // Extreme edge-case: all 999 suffixes taken → append nanos.
        if tokio::fs::try_exists(base_dir.join(&name))
            .await
            .unwrap_or(false)
        {
            let ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos();
            name = format!("{stem}-{ns}.md");
        }
    }
    name
}

/// Convert a list of [`ChatBlock`] messages into a Markdown string, without
/// safety ratings: the shape the tests of the export's layout read.
#[cfg(test)]
pub(crate) fn messages_to_markdown(
    messages: &[ChatBlock],
    session_name: &str,
    ssh_info: &Option<String>,
) -> String {
    messages_to_markdown_rated(messages, session_name, ssh_info, &ExportSafety::default())
}

/// Convert a list of [`ChatBlock`] messages into a Markdown string, with each
/// rated command's safety rating written after it (#663) and the scorer named
/// in the header. A command without a rating reads exactly as in an unrated
/// export.
///
/// `pub(crate)` because the runbook task (#401) hands the LLM the exact
/// transcript conversion the `.md` export is written from.
pub(crate) fn messages_to_markdown_rated(
    messages: &[ChatBlock],
    session_name: &str,
    ssh_info: &Option<String>,
    safety: &ExportSafety,
) -> String {
    let mut md = String::new();
    md.push_str(&format!("# Session: {session_name}\n\n"));
    let ts = chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string();
    md.push_str(&format!("Date: {ts}\n"));
    if let Some(ref info) = ssh_info {
        md.push_str(&format!("Target: {info}\n"));
    }
    if let Some(line) = safety.header() {
        md.push_str(&line);
        md.push('\n');
    }
    md.push_str("\n---\n\n");

    for (idx, block) in messages.iter().enumerate() {
        match block {
            ChatBlock::User(s) => {
                md.push_str(&format!("**You:** {s}\n\n"));
            }
            ChatBlock::Agent(s) => {
                md.push_str(&format!("**Agent:** {s}\n\n"));
            }
            ChatBlock::Command {
                command,
                explanation,
                output,
                approved,
                ..
            } => {
                if !explanation.is_empty() {
                    md.push_str(&format!("> {explanation}\n\n"));
                }
                md.push_str(&format!("**$ {command}**"));
                if let Some(score) = safety.by_block.get(&idx) {
                    md.push(' ');
                    md.push_str(&score.export_note(safety.thresholds));
                }
                if !*approved {
                    md.push_str(" *(denied)*");
                }
                md.push('\n');
                if let Some(out) = output {
                    let max_ticks = out
                        .chars()
                        .fold((0usize, 0usize), |(max, cur), ch| {
                            if ch == '`' {
                                let cur = cur + 1;
                                (max.max(cur), cur)
                            } else {
                                (max, 0)
                            }
                        })
                        .0;
                    let fence = "`".repeat((max_ticks + 1).max(3_usize));
                    md.push_str(&fence);
                    md.push('\n');
                    md.push_str(out);
                    if !out.ends_with('\n') {
                        md.push('\n');
                    }
                    md.push_str(&fence);
                    md.push('\n');
                }
                md.push('\n');
            }
            ChatBlock::Error(s) => {
                md.push_str(&format!("**Error:** {s}\n\n"));
            }
            // A multi-line note — a configuration diff (#718) — keeps its
            // lines as written: italics would turn `- line` into a list.
            ChatBlock::System(s) if s.contains('\n') => {
                let longest = s
                    .split(|c| c != '`')
                    .map(str::len)
                    .max()
                    .unwrap_or(0);
                let fence = "`".repeat(longest.max(2) + 1);
                md.push_str(&format!("{fence}text\n{}\n{fence}\n\n", s.trim_end()));
            }
            ChatBlock::System(s) => {
                md.push_str(&format!("*{s}*\n\n"));
            }
            ChatBlock::Summary {
                text,
                replaced_blocks,
            } => {
                md.push_str(&format!(
                    "**Summary of {replaced_blocks} earlier blocks:**\n\n{text}\n\n"
                ));
            }
        }
    }
    md
}

impl App {
    /// Create a new app with pre-loaded chat history (for session restore).
    pub fn with_history(
        target_name: String,
        confirm_mode: CommandConfirmMode,
        messages: Vec<ChatBlock>,
        input_history: Vec<String>,
        llm_profile: Option<String>,
        tokens_in: u64,
        tokens_out: u64,
        cost_usd: Option<f64>,
        per_profile: HashMap<String, filar_core::ProfileUsage>,
        last_served_model: Option<String>,
        model_per_profile: HashMap<String, String>,
        profiles: &[filar_core::LlmProfile],
        default_profile_name: &str,
    ) -> Self {
        let mut app = Self::new(target_name, confirm_mode);
        if !messages.is_empty() {
            app.messages = messages;
            app.message_rev = app.message_rev.wrapping_add(1);
            app.push_message(ChatBlock::System(
                "Session restored — history loaded from disk".into(),
            ));
        }
        app.input_history = input_history;
        app.history_pos = None;
        {
            let s = app.active_session_mut();
            s.tokens_in = tokens_in;
            s.tokens_out = tokens_out;
            s.cost_usd = cost_usd;
            s.per_profile = per_profile;
            s.last_served_model = last_served_model;
            s.model_per_profile = model_per_profile;
            // Not restored on purpose — see `apply_loaded_session`.
            s.last_prompt_tokens = None;
            s.context_full_notice_shown = false;
            s.pending_compaction = None;
            s.history_epoch = s.history_epoch.wrapping_add(1);
            // A restored history is a different context: whatever the previous
            // one could or could not be reduced to says nothing about it.
            s.compacted_without_relief = false;
            s.compaction_exhausted = false;
        }
        let default_name = if default_profile_name.is_empty() {
            "default"
        } else {
            default_profile_name
        };
        if let Some(profile) = llm_profile {
            if profile.is_empty() {
                // Old session (pre-0.7.0 fix): silently fall back to default.
                app.llm_profile = Some(default_name.to_string());
            } else if profiles.iter().any(|p| p.name == profile) {
                app.llm_profile = Some(profile);
            } else {
                app.llm_profile = Some(default_name.to_string());
                app.push_message(ChatBlock::System(format!(
                    "Profile '{}' not found — using '{}'",
                    profile, default_name
                )));
            }
        }
        app.tokens_in = tokens_in;
        app.tokens_out = tokens_out;
        app
    }

    /// Record that an agent request is about to be sent and capture the active
    /// LLM profile so that the response's token usage and served model are
    /// attributed to the correct profile, even if the user switches profiles
    /// before the response arrives.
    /// Answer the "password in the chat" window (#752): `y` turns every
    /// found value into a Ctrl+P secret and sends the message with the
    /// variable names, `n` sends it as typed and remembers the values, `Esc`
    /// returns to editing.
    pub(crate) fn handle_chat_password_key(&mut self, key: crossterm::event::KeyEvent) {
        match key.code {
            crossterm::event::KeyCode::Char('y' | 'Y' | 'н' | 'Н') => self.resolve_chat_password(true),
            crossterm::event::KeyCode::Char('n' | 'N' | 'т' | 'Т') => self.resolve_chat_password(false),
            crossterm::event::KeyCode::Esc => self.pending_chat_password = None,
            _ => {}
        }
    }

    /// Send a held-back message after the user's answer (#752).
    pub(crate) fn resolve_chat_password(&mut self, convert: bool) {
        let Some(pending) = self.pending_chat_password.take() else {
            return;
        };
        let text = if convert {
            let mut names = Vec::with_capacity(pending.found.len());
            for pw in &pending.found {
                self.secret_counter += 1;
                let name = format!("$FILAR_SECRET_{}", self.secret_counter);
                self.secrets.insert(name.clone(), pw.value(&pending.text));
                self.push_message(ChatBlock::System(format!(
                    "Password from the message saved as {name} (hidden)"
                )));
                names.push(name);
            }
            crate::chat_password::replace_with(&pending.text, &pending.found, &names)
        } else {
            for pw in &pending.found {
                let value = pw.value(&pending.text).to_string();
                if self.chat_passwords.iter().any(|(_, v)| *v == value) {
                    continue;
                }
                self.chat_password_counter += 1;
                let name = format!("$FILAR_CHAT_PASSWORD_{}", self.chat_password_counter);
                // A masking slot: exports, the audit journal and command
                // output show a marker instead of the value.
                self.secrets.insert(name.clone(), value.clone());
                self.chat_passwords.push((name, value));
            }
            pending.text
        };
        if self.input_history.last() != Some(&text) {
            self.input_history.push(text.clone());
        }
        self.history_pos = None;
        self.push_message(ChatBlock::User(text.clone()));
        self.scroll = 0;
        self.input.clear();
        self.cursor_pos = 0;
        self.begin_agent_request(text);
    }

    /// Whether `command` contains a password the user sent in the chat
    /// (#752).
    pub(crate) fn contains_chat_password(&self, command: &str) -> bool {
        self.chat_passwords
            .iter()
            .any(|(_, value)| command.contains(value.as_str()))
    }

    /// `command` with every chat password replaced by its marker, for the
    /// confirmation window (#752).
    pub(crate) fn mask_chat_passwords(&self, command: &str) -> String {
        let mut out = command.to_string();
        let mut sorted: Vec<&(String, String)> = self.chat_passwords.iter().collect();
        // Longest value first, so a value that contains another is masked whole.
        sorted.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
        for (name, value) in sorted {
            out = out.replace(value.as_str(), &filar_core::secret_marker(name));
        }
        out
    }

    fn begin_agent_request(&mut self, input: String) {
        let profile = self
            .llm_profile
            .clone()
            .unwrap_or_else(|| self.default_profile_name.clone());
        self.report_context_fill(&profile);
        self.mode = AppMode::Thinking;
        self.agent_running = true;
        self.pending_input = Some(input);
        self.active_session_mut().pending_llm_profile = Some(profile);
    }

    /// Compaction threshold for a profile, in prompt tokens (`0` = disabled).
    ///
    /// An unknown profile falls back to the built-in default so that behaviour
    /// does not depend on whether a profile list was configured at all.
    pub fn compact_at_tokens_for(&self, profile_name: &str) -> u64 {
        self.profiles
            .iter()
            .find(|p| p.name == profile_name)
            .map(|p| p.compact_at_tokens)
            .unwrap_or(filar_core::DEFAULT_COMPACT_AT_TOKENS)
    }

    /// Decide whether the history should be compacted before this request, and
    /// announce it in the feed.
    ///
    /// Called before the request is sent rather than when the response
    /// arrives, so the user is not made to wait on anything after their
    /// answer. The decision is recorded in `pending_compaction`; the summary
    /// itself is produced by the runner, which is where the LLM client lives.
    ///
    /// Compaction must never be silent: the user has to be able to tell why
    /// the agent stopped remembering the beginning of the conversation.
    fn report_context_fill(&mut self, profile_name: &str) {
        let threshold = self.compact_at_tokens_for(profile_name);
        let used = self.active_session().last_prompt_tokens;

        if !filar_core::should_compact(used, threshold) {
            // Back below the threshold (a new session, or a smaller request):
            // arm the notice again, and forget that the last compaction did
            // not help — it evidently did, or the history has moved on.
            let s = self.active_session_mut();
            s.context_full_notice_shown = false;
            s.compacted_without_relief = false;
            s.compaction_exhausted = false;
            return;
        }
        if self.active_session().compaction_exhausted {
            // Already told them; saying it again every turn helps nobody.
            return;
        }
        if self.active_session().compacted_without_relief {
            // Still above the threshold immediately after a compaction: the
            // head is already folded and what remains is the verbatim tail.
            // Compacting again cannot reduce it, so say so once and stop
            // rather than spending another summary request (#378).
            let used = used.unwrap_or(0);
            self.active_session_mut().compaction_exhausted = true;
            self.push_message(ChatBlock::System(format!(
                "Context is still at {used} prompt tokens after compacting, at or above the \
                 {threshold} threshold for profile '{profile_name}'. The history cannot be \
                 reduced further - start a new session to continue with a clean context."
            )));
            return;
        }
        if self.active_session().context_full_notice_shown {
            return;
        }

        let used = used.unwrap_or(0);
        let boundary = filar_core::compaction_boundary(
            &self.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        warn!(
            profile = %profile_name,
            last_prompt_tokens = used,
            threshold,
            compactable_blocks = boundary,
            "context reached the compaction threshold"
        );
        self.active_session_mut().context_full_notice_shown = true;

        if boundary == 0 {
            // Above the threshold but the whole history is the verbatim tail:
            // there is nothing to fold, and promising otherwise would be a lie.
            self.push_message(ChatBlock::System(format!(
                "Context is at {used} prompt tokens, at or above the {threshold} threshold \
                 for profile '{profile_name}', but the history is too short to compact."
            )));
            return;
        }

        self.push_message(ChatBlock::System(format!(
            "Context is at {used} prompt tokens, at or above the {threshold} threshold \
             for profile '{profile_name}'. Compacting the first {boundary} blocks of history."
        )));
        self.active_session_mut().pending_compaction = Some(boundary);
    }

    /// Compact the history on the user's own initiative (Ctrl+K), without
    /// waiting for the threshold.
    ///
    /// Deliberately independent of `compact_at_tokens`: the point is to fold
    /// the history before moving on to a new phase of work, and that decision
    /// is the user's. It therefore also works when compaction is disabled with
    /// `compact_at_tokens = 0`.
    fn request_manual_compaction(&mut self) {
        if self.agent_running {
            self.push_message(ChatBlock::System(
                "Cannot compact while the agent is working - wait for it to finish.".into(),
            ));
            return;
        }

        let boundary = filar_core::compaction_boundary(
            &self.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        if boundary == 0 {
            self.push_message(ChatBlock::System(
                "Nothing to compact yet - the whole history is still recent.".into(),
            ));
            return;
        }
        if self.active_session().pending_compaction.is_some() {
            return;
        }

        self.push_message(ChatBlock::System(format!(
            "Compacting the first {boundary} blocks of history on request."
        )));
        self.active_session_mut().pending_compaction = Some(boundary);
    }

    /// Apply a summary produced by the runner, replacing the compacted head.
    ///
    /// `boundary` is echoed back from the request so a history that changed
    /// while the summary was being produced cannot be cut at a stale index.
    /// The active session's whole conversation: everything compaction folded
    /// away, followed by what the feed currently shows.
    ///
    /// `messages` alone is the *context* — the compacted view the model is
    /// sent. Anything that claims to be a record of the session rather than a
    /// view of its context wants this instead (#379).
    pub fn full_history(&self) -> Vec<ChatBlock> {
        let s = self.active_session();
        if s.folded_history.is_empty() {
            return s.messages.clone();
        }
        let mut out = Vec::with_capacity(s.folded_history.len() + s.messages.len());
        out.extend_from_slice(&s.folded_history);
        out.extend_from_slice(&s.messages);
        out
    }

    pub fn apply_compaction(&mut self, boundary: usize, summary: String) {
        // The history may have moved while the summary was being produced: the
        // user can cancel the run or restore a saved session, and cutting the
        // result into a history it was not made from would silently lose turns.
        // `pending_compaction` is the session's own record of what it is
        // waiting for, and every path that replaces a history clears it.
        if self.active_session().pending_compaction != Some(boundary) {
            // `info`: the summary was paid for, and this line is the only
            // trace of it (#819).
            info!(boundary, "discarding a stale compaction result");
            return;
        }

        let before = self.active_session().messages.len();
        if boundary == 0 || boundary > before {
            self.active_session_mut().pending_compaction = None;
            return;
        }

        let compacted =
            filar_core::compact_history(&self.active_session().messages, boundary, &summary);
        let after = compacted.len();
        // The head leaves `messages` — that is the point of compaction — but it
        // does not leave the session. The transcript and the saved file are
        // written from `folded_history` followed by `messages`, so folding the
        // context the model carries never costs the user the record of what
        // happened (#379).
        let folded: Vec<_> = self.active_session().messages[..boundary].to_vec();
        let folded_offset = self.active_session().folded_history.len();
        self.active_session_mut().folded_history.extend(folded);
        self.active_session_mut().messages = compacted;
        self.active_session_mut().pending_compaction = None;
        // Safety badges follow their blocks (#551): the kept tail moves up by
        // the folded head, less the summary that replaces it.
        let shift = before - after;
        // The folded head keeps its ratings for the export (#663): its blocks
        // now sit in `folded_history` after the ones folded before.
        let links = std::mem::take(&mut self.active_session_mut().block_proposals);
        let (kept, folded_links): (HashMap<_, _>, HashMap<_, _>) =
            links.into_iter().partition(|(idx, _)| *idx >= boundary);
        self.active_session_mut().block_proposals = kept
            .into_iter()
            .map(|(idx, link)| (idx - shift, link))
            .collect();
        self.active_session_mut().folded_block_proposals.extend(
            folded_links
                .into_iter()
                .map(|(idx, link)| (folded_offset + idx, link)),
        );
        // Log query details likewise (#584): folded blocks lose theirs.
        let details = std::mem::take(&mut self.active_session_mut().log_details);
        self.active_session_mut().log_details = details
            .into_iter()
            .filter(|(idx, _)| *idx >= boundary)
            .map(|(idx, detail)| (idx - shift, detail))
            .collect();
        // The stored figure described the context that was just folded away.
        // Left in place, the status bar would show the pre-compaction fill —
        // and its warning colour — until the next response; `None` reads as
        // "not measured since the fold" (#399).
        self.active_session_mut().last_prompt_tokens = None;
        // Re-arm the threshold. The flag records that the notice was shown for
        // one crossing; leaving it set after a compaction that did not bring
        // the context back under the threshold — a large tail, a long summary —
        // would mean compaction never fires again for the rest of the session.
        self.active_session_mut().context_full_notice_shown = false;
        // Until the context is measured below the threshold again, a further
        // compaction is known to be pointless (#378).
        self.active_session_mut().compacted_without_relief = true;
        // Block indices moved, so any user collapse overrides now point at the
        // wrong blocks.
        self.collapsed_overrides.clear();
        self.message_rev = self.message_rev.wrapping_add(1);
        self.selection = None;

        self.push_message(ChatBlock::System(format!(
            "History compacted: {before} blocks to {after}. The summary is in the feed above."
        )));
    }

    /// Report that compaction failed, leaving the history untouched.
    /// Add a summarising call's token usage to the session that paid for it.
    ///
    /// Deliberately not routed through [`filar_agent::AgentEvent::TokenUsage`].
    /// That arm also records `last_prompt_tokens` — the measured size of the
    /// context actually sent, and the trigger compaction fires on (#376). A
    /// summary's prompt is the head being folded, sent as its own request, so
    /// feeding it in there would move the trigger by an amount that has nothing
    /// to do with how full the session's context is. Arbiter usage is left out
    /// of that figure for the same reason.
    ///
    /// `profile` is the one the run was spawned with, carried on the event
    /// rather than read from `pending_llm_profile` here. Cancelling a turn does
    /// not abort the summarising call, so it can still be in flight while the
    /// user switches profile and sends another turn — which overwrites
    /// `pending_llm_profile` and would put this cost on a profile that never
    /// computed it (review of #391). Passing it also leaves the cheap-profile
    /// summariser from the #377 spec a place to plug into: it would set this
    /// field and nothing here would change.
    fn record_summary_usage(&mut self, usage: &filar_agent::TokenUsage, profile: String) {
        let idx = self.active;
        self.record_summary_usage_for(idx, usage, profile);
    }

    /// Charge `usage` to session `idx` as `profile` computed it (#391).
    ///
    /// Split out of [`Self::record_summary_usage`] so a runbook completing
    /// for a background tab is billed to *that* tab even though the user has
    /// since switched away — the call was made on its session, and the
    /// outcome lands in its feed (#401).
    fn record_summary_usage_for(
        &mut self,
        idx: usize,
        usage: &filar_agent::TokenUsage,
        profile: String,
    ) {
        let tokens_in = usage.prompt_tokens.unwrap_or(0);
        let tokens_out = usage.completion_tokens.unwrap_or(0);
        let cost = usage.cost;
        let s = &mut self.sessions[idx];
        s.tokens_in += tokens_in;
        s.tokens_out += tokens_out;
        if let Some(c) = cost {
            let total = s.cost_usd.unwrap_or(0.0) + c;
            s.cost_usd = Some((total * 10000.0).round() / 10000.0);
        }
        let pu = s.per_profile.entry(profile).or_default();
        pu.tokens_in += tokens_in;
        pu.tokens_out += tokens_out;
    }

    pub fn report_compaction_failure(&mut self, error: String) {
        self.active_session_mut().pending_compaction = None;
        // The context is as full as it was: the next turn may try again.
        self.active_session_mut().context_full_notice_shown = false;
        self.push_message(ChatBlock::System(format!(
            "History compaction failed ({error}). Continuing with the full history."
        )));
    }

    /// Tags of the currently active SSH target (#413), resolved from the
    /// configured target list by the `user@host:port` key — the same match
    /// the Ctrl+O overlay uses. Ad-hoc `!ssh` sessions and hosts absent from
    /// the config have no tags.
    pub fn active_ssh_tags(&self) -> Vec<String> {
        if let Some(kube) = &self.kube {
            return kube.target.tags.clone();
        }
        if let Some(winrm) = &self.winrm {
            return winrm.target.tags.clone();
        }
        if let Some(net) = &self.net {
            return net.target.tags.clone();
        }
        if let Some(db) = &self.db {
            return db.target.tags.clone();
        }
        let Some(info) = self.ssh_info.as_deref() else {
            return Vec::new();
        };
        self.ssh_targets
            .iter()
            .find(|t| format!("{}@{}:{}", t.user, t.host, t.port) == info)
            .map(|t| t.tags.clone())
            .unwrap_or_default()
    }

    /// Effective confirmation mode for a target with the given `tags` (#414).
    ///
    /// When at least one `[[tag_policies]]` entry matches, the tab's own mode
    /// is tightened to the strictest of the tab's mode, the global mode and
    /// all matching policies — only ever raised, never lowered. Without a
    /// matching policy the tab's own mode stands (the F2 toggle stays free).
    fn confirm_mode_for_tags(&self, tags: &[String]) -> CommandConfirmMode {
        let own = self.sessions[self.active].confirm_mode;
        match filar_core::tag_policy_floor(self.global_confirm_mode, &self.tag_policies, tags) {
            Some(floor) => own.strictest(floor),
            None => own,
        }
    }

    /// Re-apply the tag-policy floor to the App-level mode mirror (#414).
    ///
    /// Called whenever the active tab, its SSH target, or the tab's own mode
    /// changes. The tab's stored mode is the user's own choice (F2-editable)
    /// and stays untouched; the mirror is the value shown in the status bar
    /// and handed to the agent's confirm gate.
    ///
    /// A swap still in flight
    /// ([`ctrl_o_pending_tags`](Self::ctrl_o_pending_tags)) folds its
    /// target's tags next to the active transport's: until the transport
    /// actually changes, commands keep running on the old host, so a
    /// mid-window sync (F2, tab switch) must neither drop the new target's
    /// floor nor release the old one (#414 review).
    pub fn sync_confirm_mode(&mut self) {
        let mut tags = self.active_ssh_tags();
        if let Some(pending) = &self.ctrl_o_pending_tags {
            tags.extend(pending.iter().cloned());
        }
        self.confirm_mode = self.confirm_mode_for_tags(&tags);
    }

    /// The in-flight Ctrl+O swap is over: stop folding the pending target's
    /// tag-policy floor and recompute from the transport that is actually
    /// active now (#414 review).
    ///
    /// Called by the runner when `TransportChanged` lands or the connect
    /// dies (`TransportSwapFailed`), and by the app when password entry for
    /// the pending connect is cancelled. This is the only moment a policy
    /// floor may be released.
    pub fn settle_pending_swap(&mut self) {
        self.ctrl_o_pending_tags = None;
        self.sync_confirm_mode();
    }

    /// Render the active target's tags as a `[a,b]` status-bar segment, or
    /// `None` when the target has no tags or the segment does not fit into
    /// `max_len` terminal cells (`max_len` is a column budget: a
    /// double-width tag must not overshoot it).
    ///
    /// All-or-nothing on purpose: a truncated list could silently hide a
    /// `prod` tag — the one thing the segment exists to surface (#413).
    ///
    /// Control characters are stripped before rendering: config-sourced
    /// tags never pass through the launcher's `parse_tags`, and the segment
    /// is written to the terminal verbatim (#413 review).
    pub fn format_tags_segment(&self, max_len: usize) -> Option<String> {
        let tags: Vec<String> = self
            .active_ssh_tags()
            .iter()
            .map(|t| t.chars().filter(|c| !c.is_control()).collect::<String>())
            .filter(|t| !t.is_empty())
            .collect();
        if tags.is_empty() {
            return None;
        }
        let segment = format!("[{}]", tags.join(","));
        (unicode_width::UnicodeWidthStr::width(segment.as_str()) <= max_len).then_some(segment)
    }

    /// Open the host-selection overlay. The cursor starts on the currently
    /// active SSH target (or `local` if not connected via SSH).
    fn open_host_select(&mut self) {
        // Fresh filters on every open (#415): the overlay always starts as
        // the full grouped list.
        self.host_select_query.clear();
        self.host_select_tag_filter = None;
        if self.ssh_targets.is_empty()
            && self.kube_clusters.is_empty()
            && self.winrm_targets.is_empty()
            && self.net_targets.is_empty()
            && self.db_targets.is_empty()
        {
            self.push_message(ChatBlock::System("No [[ssh_targets]] configured. Add targets in config.toml, then restart filar.\nSyntax: [[ssh_targets]] + name/host/user + [ssh_targets.auth] type = \"agent\"".into()));
        }
        let list_size = self.db_selection_base() + self.db_targets.len();
        // Derive current position from the active SSH target — or, in the
        // fleet layer, from the fleet's group (#432).
        let fleet_group = self.sessions[self.active].fleet.as_ref().and_then(|f| {
            self.host_groups
                .iter()
                .position(|g| g.name == f.group_name())
        });
        let current = if let Some(g) = fleet_group {
            1 + self.ssh_targets.len() + self.kube_clusters.len() + g
        } else if let Some(kube) = &self.kube {
            self.kube_clusters
                .iter()
                .position(|target| target.name == kube.target.name)
                .map(|i| 1 + self.ssh_targets.len() + i)
                .unwrap_or(0)
        } else if let Some(winrm) = &self.winrm {
            self.winrm_targets
                .iter()
                .position(|target| target.name == winrm.target.name)
                .map(|i| self.winrm_selection_base() + i)
                .unwrap_or(0)
        } else if let Some(net) = &self.net {
            self.net_targets
                .iter()
                .position(|target| target.name == net.target.name)
                .map(|i| self.net_selection_base() + i)
                .unwrap_or(0)
        } else if let Some(db) = &self.db {
            self.db_targets
                .iter()
                .position(|target| target.name == db.target.name)
                .map(|i| self.db_selection_base() + i)
                .unwrap_or(0)
        } else if let Some(ref info) = self.ssh_info {
            self.ssh_targets
                .iter()
                .position(|t| format!("{}@{}:{}", t.user, t.host, t.port) == *info)
                .map(|i| i + 1)
                .unwrap_or(0)
        } else {
            0
        };
        self.host_select_index = current.min(list_size.saturating_sub(1));
        self.host_select_visible = true;
    }

    /// Distinct tags across configured targets, in first-appearance order.
    ///
    /// Drives the `Tab` tag-filter cycle in the host-selection overlay (#415).
    fn host_select_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = Vec::new();
        for t in &self.ssh_targets {
            for tag in &t.tags {
                if !tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                    tags.push(tag.clone());
                }
            }
        }
        for target in &self.kube_clusters {
            for tag in &target.tags {
                if !tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                    tags.push(tag.clone());
                }
            }
        }
        // Database tags (#724 review): Tab can filter to them too.
        for target in &self.db_targets {
            for tag in &target.tags {
                if !tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                    tags.push(tag.clone());
                }
            }
        }
        tags
    }

    /// Build the filtered, grouped host-selection view (#415).
    ///
    /// `query` matches case-insensitively against a target's name,
    /// `user@host:port`, or any tag; the `local` row matches the literal
    /// `local` and hides under an active tag filter (local carries no tags).
    /// Targets group under their primary tag (first entry of `tags`), in
    /// first-appearance order; untagged hosts form the trailing group.
    pub(crate) fn host_select_rows_filtered(
        &self,
        query: &str,
        tag: Option<&str>,
    ) -> Vec<HostSelectRow> {
        let q = query.trim().to_lowercase();
        let mut rows = Vec::new();
        // In the fleet the overlay drills into the fleet's own hosts (#433):
        // `local` and hosts outside the fleet are not offered.
        // Choosing a file panel's source (#535): every host, never a group.
        let for_panel = self.host_select_for_panel.is_some();
        let fleet = if for_panel {
            None
        } else {
            self.sessions[self.active].fleet.as_ref()
        };
        let can_enter_pod = !for_panel
            && fleet.is_none()
            && tag.is_none()
            && self.in_cluster_tab()
            && self.kube.as_ref().is_some_and(|kube| kube.namespace.is_some());
        if can_enter_pod && (q.is_empty() || "войти в под enter pod".contains(&q)) {
            rows.push(HostSelectRow::EnterPod);
        }
        if fleet.is_none() && tag.is_none() && (q.is_empty() || "local".contains(&q)) {
            rows.push(HostSelectRow::Local);
        }
        let mut tagged: Vec<(String, Vec<usize>)> = Vec::new();
        let mut untagged: Vec<usize> = Vec::new();
        for (i, t) in self.ssh_targets.iter().enumerate() {
            if fleet.is_some_and(|f| !f.contains(&t.name)) {
                continue;
            }
            if let Some(tf) = tag {
                if !t.tags.iter().any(|x| x.eq_ignore_ascii_case(tf)) {
                    continue;
                }
            }
            if !q.is_empty() {
                let name = t.name.to_lowercase();
                let info = format!("{}@{}:{}", t.user, t.host, t.port).to_lowercase();
                let hit = name.contains(&q)
                    || info.contains(&q)
                    || t.tags.iter().any(|x| x.to_lowercase().contains(&q));
                if !hit {
                    continue;
                }
            }
            match t.tags.first() {
                Some(tag) => match tagged.iter_mut().find(|(g, _)| g.eq_ignore_ascii_case(tag)) {
                    Some((_, idxs)) => idxs.push(i),
                    None => tagged.push((tag.clone(), vec![i])),
                },
                None => untagged.push(i),
            }
        }
        for (tag, idxs) in tagged {
            rows.push(HostSelectRow::Header {
                tag: Some(tag),
                count: idxs.len(),
            });
            rows.extend(idxs.into_iter().map(HostSelectRow::Target));
        }
        if !untagged.is_empty() {
            rows.push(HostSelectRow::Header {
                tag: None,
                count: untagged.len(),
            });
            rows.extend(untagged.into_iter().map(HostSelectRow::Target));
        }
        // Kubernetes clusters are agent targets, never file-panel sources or
        // fleet hosts. Their flat indices follow local and all SSH targets.
        let clusters: Vec<usize> = self
            .kube_clusters
            .iter()
            .enumerate()
            .filter(|_| fleet.is_none() && !for_panel)
            .filter(|(_, target)| {
                tag.is_none_or(|tf| target.tags.iter().any(|t| t.eq_ignore_ascii_case(tf)))
                    && (q.is_empty()
                        || target.name.to_lowercase().contains(&q)
                        || target.context.to_lowercase().contains(&q)
                        || target.tags.iter().any(|t| t.to_lowercase().contains(&q)))
            })
            .map(|(i, _)| i)
            .collect();
        if !clusters.is_empty() {
            rows.push(HostSelectRow::KubeHeader {
                count: clusters.len(),
            });
            let base = 1 + self.ssh_targets.len();
            rows.extend(clusters.into_iter().map(|cluster| HostSelectRow::Kube {
                cluster,
                selection: base + cluster,
            }));
        }
        // Host groups (#432): fleet entry points, after every target. SSH
        // rules match their tags; Kubernetes groups also match their cluster,
        // namespace, selector and the selected clusters' tags.
        let groups: Vec<usize> = self
            .host_groups
            .iter()
            .enumerate()
            .filter(|_| !for_panel)
            .filter(|(_, g)| {
                let kube_tag = |tf: &str| {
                    g.kube.as_ref().is_some_and(|kube| {
                        kube.clusters.iter().any(|name| {
                            self.kube_clusters.iter().any(|target| {
                                target.name == *name
                                    && target.tags.iter().any(|t| t.eq_ignore_ascii_case(tf))
                            })
                        })
                    })
                };
                let tag_hit = tag.is_none_or(|tf| {
                    g.match_tags.iter().any(|t| t.eq_ignore_ascii_case(tf)) || kube_tag(tf)
                });
                let query_hit = q.is_empty()
                    || g.name.to_lowercase().contains(&q)
                    || g.match_tags.iter().any(|t| t.to_lowercase().contains(&q))
                    || g.kube.as_ref().is_some_and(|kube| {
                        kube.namespace.to_lowercase().contains(&q)
                            || kube
                                .selector
                                .as_ref()
                                .is_some_and(|selector| selector.to_lowercase().contains(&q))
                            || kube
                                .clusters
                                .iter()
                                .any(|cluster| cluster.to_lowercase().contains(&q))
                    });
                tag_hit && query_hit
            })
            .map(|(i, _)| i)
            .collect();
        if !groups.is_empty() {
            rows.push(HostSelectRow::GroupsHeader {
                count: groups.len(),
            });
            let base = 1 + self.ssh_targets.len() + self.kube_clusters.len();
            rows.extend(groups.into_iter().map(|group| HostSelectRow::Group {
                group,
                selection: base + group,
            }));
        }
        // WinRM targets (#711): agent targets like clusters — never fleet
        // hosts or file-panel sources (no SFTP over WinRM).
        let winrm: Vec<usize> = self
            .winrm_targets
            .iter()
            .enumerate()
            .filter(|_| fleet.is_none() && !for_panel)
            .filter(|(_, target)| {
                tag.is_none_or(|tf| target.tags.iter().any(|t| t.eq_ignore_ascii_case(tf)))
                    && (q.is_empty()
                        || target.name.to_lowercase().contains(&q)
                        || target.host.to_lowercase().contains(&q)
                        || target.username.to_lowercase().contains(&q)
                        || target.tags.iter().any(|t| t.to_lowercase().contains(&q)))
            })
            .map(|(i, _)| i)
            .collect();
        if !winrm.is_empty() {
            rows.push(HostSelectRow::WinrmHeader { count: winrm.len() });
            let base = self.winrm_selection_base();
            rows.extend(winrm.into_iter().map(|target| HostSelectRow::Winrm {
                target,
                selection: base + target,
            }));
        }
        // Network devices (#717): agent targets like WinRM — not fleet
        // hosts (#718 adds network fleets) and not file-panel sources.
        let net: Vec<usize> = self
            .net_targets
            .iter()
            .enumerate()
            .filter(|_| fleet.is_none() && !for_panel)
            .filter(|(_, target)| {
                tag.is_none_or(|tf| target.tags.iter().any(|t| t.eq_ignore_ascii_case(tf)))
                    && (q.is_empty()
                        || target.name.to_lowercase().contains(&q)
                        || target.host.to_lowercase().contains(&q)
                        || target.username.to_lowercase().contains(&q)
                        || target.vendor.as_str().contains(&q)
                        || target.tags.iter().any(|t| t.to_lowercase().contains(&q)))
            })
            .map(|(i, _)| i)
            .collect();
        if !net.is_empty() {
            rows.push(HostSelectRow::NetHeader { count: net.len() });
            let base = self.net_selection_base();
            rows.extend(net.into_iter().map(|target| HostSelectRow::Net {
                target,
                selection: base + target,
            }));
        }
        // Databases (#724): agent targets like network devices — not fleet
        // hosts and not file-panel sources.
        let db: Vec<usize> = self
            .db_targets
            .iter()
            .enumerate()
            .filter(|_| fleet.is_none() && !for_panel)
            .filter(|(_, target)| {
                tag.is_none_or(|tf| target.tags.iter().any(|t| t.eq_ignore_ascii_case(tf)))
                    && (q.is_empty()
                        || target.name.to_lowercase().contains(&q)
                        || target.host.to_lowercase().contains(&q)
                        || target.user.to_lowercase().contains(&q)
                        || target.database.as_deref().is_some_and(|d| d.to_lowercase().contains(&q))
                        || target.engine.as_str().contains(&q)
                        || target.tags.iter().any(|t| t.to_lowercase().contains(&q)))
            })
            .map(|(i, _)| i)
            .collect();
        if !db.is_empty() {
            rows.push(HostSelectRow::DbHeader { count: db.len() });
            let base = self.db_selection_base();
            rows.extend(db.into_iter().map(|target| HostSelectRow::Db {
                target,
                selection: base + target,
            }));
        }
        rows
    }

    /// The overlay view under the current search/tag filters (#415).
    pub(crate) fn host_select_rows(&self) -> Vec<HostSelectRow> {
        self.host_select_rows_filtered(
            &self.host_select_query,
            self.host_select_tag_filter.as_deref(),
        )
    }

    /// Position of the row matching the flat `host_select_index`, if visible.
    pub(crate) fn host_select_visible_pos(&self, rows: &[HostSelectRow]) -> Option<usize> {
        rows.iter()
            .position(|r| r.selection_index() == Some(self.host_select_index))
    }

    /// After a filter change: keep the cursor on a visible row — snap to the
    /// first selectable row when the selected target fell out of the view.
    fn host_select_ensure_visible(&mut self) {
        let rows = self.host_select_rows();
        if self.host_select_visible_pos(&rows).is_some() {
            return;
        }
        if let Some(idx) = rows.iter().find_map(HostSelectRow::selection_index) {
            self.host_select_index = idx;
        }
    }

    /// Move the overlay cursor by `delta` selectable rows.
    ///
    /// Group headers are skipped; the cursor clamps at both ends (no wrap,
    /// matching the pre-#415 behavior).
    fn host_select_move(&mut self, delta: isize) {
        let rows = self.host_select_rows();
        let selectable: Vec<usize> = rows
            .iter()
            .filter_map(HostSelectRow::selection_index)
            .collect();
        let Some(pos) = selectable.iter().position(|&i| i == self.host_select_index) else {
            // Defensive: a filtered-out cursor snaps to the first row
            // (ensure_visible normally keeps this from happening).
            if let Some(&first) = selectable.first() {
                self.host_select_index = first;
            }
            return;
        };
        let new_pos = if delta < 0 {
            pos.saturating_sub(1)
        } else {
            (pos + 1).min(selectable.len() - 1)
        };
        self.host_select_index = selectable[new_pos];
    }

    /// Cycle the overlay's tag filter: `None → tags[0] → … → None` (or the
    /// reverse for `forward == false`). Snaps the cursor into the new view.
    fn host_select_cycle_tag(&mut self, forward: bool) {
        let tags = self.host_select_tags();
        self.host_select_tag_filter = if tags.is_empty() {
            None
        } else {
            let cur = self
                .host_select_tag_filter
                .as_ref()
                .and_then(|c| tags.iter().position(|t| t.eq_ignore_ascii_case(c)));
            match (cur, forward) {
                (None, true) => Some(tags[0].clone()),
                (None, false) => Some(tags[tags.len() - 1].clone()),
                (Some(i), true) => tags.get(i + 1).cloned(),
                (Some(i), false) => {
                    if i == 0 {
                        None
                    } else {
                        Some(tags[i - 1].clone())
                    }
                }
            }
        };
        self.host_select_ensure_visible();
    }

    /// Confirm the host selection from the overlay: close it and trigger
    /// a delayed connection to the chosen target.
    ///
    /// Tears down any interactive PTY for this tab first (#339) so Ctrl+T
    /// cannot reuse the previous host's shell after the executor swaps.
    fn select_host(&mut self) {
        // Rows are filtered by search/tag (#415); Enter with no visible
        // match must not select a filtered-out host.
        if self
            .host_select_visible_pos(&self.host_select_rows())
            .is_none()
        {
            return;
        }
        let idx = self.host_select_index;
        self.host_select_visible = false;
        if idx == ENTER_POD_SELECTION {
            self.open_pod_select();
            return;
        }

        // Ctrl+O inside the file panels picks that panel's source (#535);
        // the tab's own host is not touched.
        if let Some(side) = self.host_select_for_panel.take() {
            let source = match idx {
                0 => crate::file_panels::PanelSource::Local,
                i if i <= self.ssh_targets.len() => crate::file_panels::PanelSource::Target(i - 1),
                _ => return,
            };
            if let Some(fp) = self.file_panels.as_mut() {
                fp.set_source(side, source, None);
            }
            return;
        }

        let kube_base = 1 + self.ssh_targets.len();
        let group_base = kube_base + self.kube_clusters.len();
        // A cluster changes this tab immediately; namespace discovery and the
        // live API connection are asynchronous runner work (#575).
        if let Some(cluster) = idx.checked_sub(kube_base).filter(|_| idx < group_base) {
            let Some(target) = self.kube_clusters.get(cluster).cloned() else {
                return;
            };
            self.abandon_pending_connects();
            self.tear_down_interactive_on_target_change();
            self.ctrl_o_pending_tags = None;
            self.ctrl_o_selection = None;
            self.ssh_info = None;
            self.winrm = None;
            // `self.net` is left to `activate_kube_target`, which queues the
            // device session for release (#717 review).
            self.cwd = None;
            self.connecting = None;
            self.activate_kube_target(target);
            return;
        }
        let winrm_base = self.winrm_selection_base();
        // A host group enters the fleet layer (#432).
        if let Some(group) = idx.checked_sub(group_base).filter(|_| idx < winrm_base) {
            if let Some(name) = self.host_groups.get(group).map(|g| g.name.clone()) {
                self.enter_fleet(&name);
            }
            return;
        }
        // Drilling into a host from the fleet (#433): the host opens as a new
        // ordinary tab with its own executor and connection; the fleet stays
        // open and never gets a transport. A host may be in the fleet and in
        // a tab at once — nothing is shared between the two.
        if self.in_fleet() {
            self.new_tab();
        }
        self.ctrl_o_selection = Some(idx);

        // A WinRM target (#711) connects like an SSH host: the runner swaps
        // the tab's executor and reports `TransportChanged`.
        let winrm = idx
            .checked_sub(winrm_base)
            .filter(|_| idx < self.net_selection_base())
            .and_then(|i| self.winrm_targets.get(i));
        // A network device (#717) connects the same way.
        let net = idx
            .checked_sub(self.net_selection_base())
            .filter(|_| idx < self.db_selection_base())
            .and_then(|i| self.net_targets.get(i));
        // So does a database (#724).
        let db = idx
            .checked_sub(self.db_selection_base())
            .and_then(|i| self.db_targets.get(i));
        let tags = if idx == 0 {
            Vec::new()
        } else if let Some(target) = winrm {
            target.tags.clone()
        } else if let Some(target) = net {
            target.tags.clone()
        } else if let Some(target) = db {
            target.tags.clone()
        } else {
            self.ssh_targets
                .get(idx - 1)
                .map(|t| t.tags.clone())
                .unwrap_or_default()
        };
        let alias = if idx == 0 {
            "~local".to_string()
        } else if let Some(target) = winrm {
            format!("~{}", target.name)
        } else if let Some(target) = net {
            format!("~{}", target.name)
        } else if let Some(target) = db {
            format!("~{}", target.name)
        } else {
            match self.ssh_targets.get(idx - 1) {
                Some(t) => format!("~{}", t.name),
                None => return, // index out of range — shouldn't happen, safe no-op
            }
        };
        // The chosen target's floor applies from now on — as a pending floor
        // that can only tighten: until the connect swaps the transport,
        // commands still run on the previous host, so this must never
        // release an existing floor (#414 review). The release lands in
        // `settle_pending_swap` when the attempt is over.
        self.ctrl_o_pending_tags = Some(tags);
        self.sync_confirm_mode();

        // A new switch aborts any switch still in flight (its handle is
        // aborted below, so it will never report back).
        self.abandon_pending_connects();
        let previous = std::mem::replace(&mut self.target_name, alias);
        self.connecting = Some(previous);
        self.tear_down_interactive_on_target_change();
        self.ctrl_o_needs_connect = true;
        if let Some(handle) = self.ctrl_o_handle.take() {
            handle.abort();
        }
        if let Some(tok) = self.ctrl_o_cancel.take() {
            tok.cancel();
        }
    }

    /// Refuse an action that would require a local or remote shell (#575).
    fn refuse_kube_shell(&mut self) {
        self.push_message(ChatBlock::System(KUBE_SHELL_REFUSAL.into()));
    }

    fn next_kube_id(&mut self) -> u64 {
        let id = self.next_kube_connection_id;
        self.next_kube_connection_id = self.next_kube_connection_id.wrapping_add(1);
        id
    }

    /// Activate a configured target and ask for its namespace.
    fn activate_kube_target(&mut self, target: filar_core::KubeCluster) {
        let sid = self.active_session().id;
        // Leaving a network device (#717 review): its session is closed now,
        // whether the namespace chooser is then confirmed or cancelled.
        self.leave_net_for_kube(sid);
        let connection_id = self.next_kube_id();
        self.target_name = target.name.clone();
        self.kube = Some(KubeTabState {
            target: target.clone(),
            namespace: None,
            connection_id,
            pod: None,
        });
        self.sync_confirm_mode();
        if target.namespaces.is_empty() {
            self.kube_namespace_select = Some(KubeNamespaceSelect {
                session_id: sid,
                connection_id,
                namespaces: Vec::new(),
                index: 0,
                loading: true,
                needs_connect: false,
            });
            self.pending_kube_connects.push(KubeConnectRequest {
                session_id: sid,
                target,
                namespace: None,
                connection_id,
                discover: true,
            });
        } else {
            let index = target
                .default_namespace
                .as_ref()
                .and_then(|default| target.namespaces.iter().position(|ns| ns == default))
                .unwrap_or(0);
            self.kube_namespace_select = Some(KubeNamespaceSelect {
                session_id: sid,
                connection_id,
                namespaces: target.namespaces.clone(),
                index,
                loading: false,
                needs_connect: true,
            });
        }
    }

    /// The tab `sid` moves to a cluster: if it was on a network device,
    /// drop the device state and queue its session for release (#717
    /// review). The runner closes it with the next loop.
    fn leave_net_for_kube(&mut self, sid: SessionId) {
        // A database tab (#724) likewise closes its connection.
        let left_net = self.net.take().is_some();
        let left_db = self.db.take().is_some();
        if left_net || left_db {
            self.pending_net_releases.push(sid);
            self.executor_detached = true;
        }
    }

    /// Device sessions to close (#717 review), taken by the runner.
    pub fn take_pending_net_releases(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.pending_net_releases)
    }

    /// Queue a direct cluster connection, replacing any older attempt.
    fn queue_kube_connection(
        &mut self,
        target: filar_core::KubeCluster,
        namespace: Option<String>,
    ) {
        let sid = self.active_session().id;
        let connection_id = self.next_kube_id();
        self.target_name = target.name.clone();
        self.ssh_info = None;
        self.winrm = None;
        self.leave_net_for_kube(sid);
        self.cwd = None;
        self.kube = Some(KubeTabState {
            target: target.clone(),
            namespace: namespace.clone(),
            connection_id,
            pod: None,
        });
        self.pending_kube_connects.push(KubeConnectRequest {
            session_id: sid,
            target,
            namespace,
            connection_id,
            discover: false,
        });
        self.sync_confirm_mode();
    }

    /// Restore a cluster by configured name and reconnect to its saved namespace.
    pub fn restore_kube_snapshot(&mut self, snapshot: filar_core::KubeSessionSnapshot) {
        self.kube_namespace_select = None;
        match self
            .kube_clusters
            .iter()
            .find(|target| target.name == snapshot.target)
            .cloned()
        {
            Some(target) => match snapshot.pod {
                // A pod tab reconnects by its saved selector or name (#565).
                Some(pod) => {
                    let namespace = snapshot
                        .namespace
                        .or_else(|| target.default_namespace.clone())
                        .unwrap_or_else(|| "default".to_string());
                    let pod_ref = filar_core::PodRef {
                        cluster: target.name.clone(),
                        namespace: namespace.clone(),
                        pod: pod.pod,
                        container: pod.container,
                    };
                    self.start_pod_connection(target, namespace, pod_ref);
                    // A restored debug tab keeps its debug prompt (#576).
                    if let Some(state) = self.kube.as_mut().and_then(|kube| kube.pod.as_mut()) {
                        state.debug_target = pod.debug_target;
                    }
                }
                None => self.queue_kube_connection(target, snapshot.namespace),
            },
            None => {
                self.kube = None;
                self.push_error(format!(
                    "Kubernetes cluster '{}' from the saved session is not configured",
                    snapshot.target
                ));
            }
        }
    }

    /// Whether an asynchronous result still belongs to the tab's current target.
    pub fn kube_connection_is_current(&self, sid: SessionId, connection_id: u64) -> bool {
        self.sessions.iter().any(|session| {
            session.id == sid
                && session
                    .kube
                    .as_ref()
                    .is_some_and(|kube| kube.connection_id == connection_id)
        })
    }

    /// Apply a successful connection or discovery result. Stale results return false.
    pub fn complete_kube_connection(
        &mut self,
        sid: SessionId,
        connection_id: u64,
        namespaces: Vec<String>,
    ) -> bool {
        if !self.kube_connection_is_current(sid, connection_id) {
            return false;
        }
        if self.kube_namespace_select.as_ref().is_some_and(|select| {
            select.session_id == sid && select.connection_id == connection_id && select.loading
        }) {
            if namespaces.is_empty() {
                self.kube_namespace_select = None;
                self.push_kube_message(
                    sid,
                    ChatBlock::Error(
                        "Kubernetes namespace discovery returned no accessible namespaces".into(),
                    ),
                );
            } else if let Some(select) = self.kube_namespace_select.as_mut() {
                select.namespaces = namespaces;
                select.index = 0;
                select.loading = false;
            }
        } else {
            let label = self
                .sessions
                .iter()
                .find(|session| session.id == sid)
                .and_then(|session| session.kube.as_ref())
                .map(|kube| {
                    format!(
                        "Connected to Kubernetes cluster {} ({})",
                        kube.target.name,
                        kube.namespace.as_deref().unwrap_or("all namespaces")
                    )
                })
                .unwrap_or_else(|| "Connected to Kubernetes cluster".into());
            self.push_kube_message(sid, ChatBlock::System(label));
        }
        true
    }

    /// Surface a connection/RBAC failure without destroying the cluster tab.
    pub fn fail_kube_connection(&mut self, sid: SessionId, connection_id: u64, error: String) {
        if !self.kube_connection_is_current(sid, connection_id) {
            return;
        }
        if self
            .kube_namespace_select
            .as_ref()
            .is_some_and(|select| select.session_id == sid && select.connection_id == connection_id)
        {
            self.kube_namespace_select = None;
        }
        self.push_kube_message(
            sid,
            ChatBlock::Error(format!("Kubernetes connection failed: {error}")),
        );
    }

    fn push_kube_message(&mut self, sid: SessionId, message: ChatBlock) {
        let Some(index) = self.find_session_idx(sid) else {
            return;
        };
        let session = &mut self.sessions[index];
        session.messages.push(message);
        session.message_rev = session.message_rev.wrapping_add(1);
        if index != self.active {
            session.has_new = true;
        }
    }

    /// Open the file panels (Ctrl+G, #535): the left one on the local disk,
    /// the right one on the tab's host. A local or fleet tab has no host to
    /// show, so the host overlay opens for the right panel at once.
    pub fn open_file_panels(&mut self) {
        if self.kube.is_some() {
            self.refuse_kube_action(pod_tab::KUBE_POD_PANELS_REFUSAL);
            return;
        }
        if self.in_winrm_tab() {
            self.refuse_winrm_action(winrm_tab::WINRM_PANELS_REFUSAL);
            return;
        }
        if self.in_net_tab() {
            self.refuse_net_action(net_tab::NET_PANELS_REFUSAL);
            return;
        }
        if self.in_db_tab() {
            self.refuse_db_action(db_tab::DB_PANELS_REFUSAL);
            return;
        }
        use crate::file_panels::{FilePanels, PanelSource, Side};
        let session = &self.sessions[self.active];
        let on_ssh = session.ssh_info.is_some() && session.fleet.is_none();
        let cwd = session.cwd.clone();
        let sid = session.id;
        let mut fp = FilePanels::new();
        fp.set_source(
            Side::Left,
            PanelSource::Local,
            if on_ssh { None } else { cwd.clone() },
        );
        if on_ssh {
            fp.set_source(Side::Right, PanelSource::TabHost(sid), cwd);
        }
        self.file_panels = Some(fp);
        if !on_ssh {
            self.choose_panel_source(Side::Right);
        }
    }

    /// Close the file panels; the runner drops their connections.
    pub fn close_file_panels(&mut self) {
        self.file_panels = None;
        self.host_select_for_panel = None;
    }

    /// Open the host overlay to choose the source of panel `side`.
    fn choose_panel_source(&mut self, side: crate::file_panels::Side) {
        if let Some(fp) = self.file_panels.as_mut() {
            fp.active = side;
        }
        self.host_select_for_panel = Some(side);
        self.open_host_select();
    }

    /// Whether a file is open in the editor of the panels (#825).
    pub fn editing_file(&self) -> bool {
        self.file_panels.as_ref().is_some_and(|fp| fp.editor.is_some())
    }

    /// Whether a window that takes the keys first is drawn over the file
    /// panels (the order is that of [`handle_key`](Self::handle_key)).
    fn window_over_panels(&self) -> bool {
        self.help_overlay_visible
            || self.audit_view.is_some()
            || self.host_select_visible
            || self.session_select_visible
            || self.save_overlay_visible
            || self.replay_preview.is_some()
            || self.replay_window_active()
            || self.kube_namespace_select.is_some()
            || self.kube_pod_select.is_some()
            || self.pending_chat_password.is_some()
            || self.debug_proposal.is_some()
    }

    /// Whether a copy's "replace?" question is asked now. It waits while a
    /// file is edited: a typed letter must not answer it (#825).
    pub fn copy_question_due(&self) -> bool {
        !self.editing_file() && self.file_copies.iter().any(|c| c.asking.is_some())
    }

    /// A key while the file panels are open.
    fn file_panels_key(&mut self, key: crossterm::event::KeyEvent) {
        use crate::file_panels::PanelsAction;
        let Some(fp) = self.file_panels.as_mut() else {
            return;
        };
        match fp.handle_key(key) {
            PanelsAction::None => {}
            PanelsAction::Paste => self.paste_from_clipboard(),
            PanelsAction::Close => self.close_file_panels(),
            PanelsAction::ChooseSource(side) => self.choose_panel_source(side),
            PanelsAction::StartCopy(plan) => self.start_copy(plan),
            PanelsAction::CancelCopy => self.cancel_copy(),
        }
    }

    /// The running copy, if any (one at a time).
    pub fn running_copy(&self) -> Option<&crate::file_panels::FileCopy> {
        self.file_copies.iter().find(|c| c.running())
    }

    /// Start a confirmed copy (#536). One copy runs at a time.
    fn start_copy(&mut self, plan: crate::file_panels::CopyPlan) {
        if self.running_copy().is_some() {
            if let Some(fp) = self.file_panels.as_mut() {
                fp.notice = Some(
                    "A copy is already running — wait for it or cancel it (Ctrl+Z / Ctrl+C)"
                        .into(),
                );
            }
            return;
        }
        self.copy_counter += 1;
        let id = self.copy_counter;
        let session = self.sessions[self.active].id;
        self.file_copies
            .push(crate::file_panels::FileCopy::new(id, session, plan.clone()));
        self.copy_requests
            .push(crate::file_panels::CopyRequest::Start { id, plan });
        self.refresh_copy_operations();
    }

    /// Cancel the running copy (Ctrl+Z in the panels).
    fn cancel_copy(&mut self) {
        if let Some(id) = self.running_copy().map(|c| c.id) {
            self.copy_requests
                .push(crate::file_panels::CopyRequest::Cancel { id });
        }
    }

    /// A copy's progress from the runner.
    pub fn apply_copy_event(&mut self, id: u64, event: filar_transport::CopyEvent) {
        if let Some(c) = self.file_copies.iter_mut().find(|c| c.id == id) {
            c.apply(event);
        }
        self.refresh_copy_operations();
    }

    /// The engine asks whether to replace `dst` (overwrite dialog).
    pub fn ask_copy_overwrite(&mut self, id: u64, dst: String) {
        if let Some(c) = self.file_copies.iter_mut().find(|c| c.id == id) {
            c.asking = Some(dst);
        }
    }

    /// A copy ended: say it in the tab's chat (failures and left-behind part
    /// files must reach the user, #531), refresh the target panel if it shows
    /// the target folder, and drop the copy from Ctrl+J and the `ops` counter
    /// (#545) — background jobs and the fleet keep their own rules.
    pub fn finish_copy(&mut self, id: u64, report: filar_transport::CopyReport) {
        let Some(pos) = self.file_copies.iter().position(|c| c.id == id) else {
            return;
        };
        let mut c = self.file_copies.remove(pos);
        c.finish(report);
        let summary = c.summary();
        let session = c.session;
        let (to_source, dst_dir) = (c.plan.to_source.clone(), c.plan.dst_dir.clone());
        if let Some(idx) = self.find_session_idx(session) {
            if idx == self.active {
                self.push_message(ChatBlock::System(summary.clone()));
            } else {
                self.sessions[idx]
                    .messages
                    .push(ChatBlock::System(summary.clone()));
            }
        }
        if let Some(fp) = self.file_panels.as_mut() {
            fp.notice = Some(summary);
            fp.refresh_if_showing(&to_source, &dst_dir);
        }
        self.refresh_copy_operations();
    }

    /// Answer the overwrite question of the running copy.
    fn answer_overwrite(&mut self, decision: filar_transport::OverwriteDecision) {
        let Some(c) = self.file_copies.iter_mut().find(|c| c.asking.is_some()) else {
            return;
        };
        c.asking = None;
        let id = c.id;
        self.copy_requests
            .push(crate::file_panels::CopyRequest::Answer { id, decision });
    }

    /// Re-list Ctrl+J operations so copies appear next to background jobs.
    fn refresh_copy_operations(&mut self) {
        self.refresh_operations_with(|sid| {
            filar_agent::background::snapshot(&sid.0.to_string(), OPS_TAIL_LINES)
        });
    }

    /// Drop the active tab's interactive terminal before a host/target switch.
    ///
    /// Queues runner teardown of the PTY backend (same as F3 restore) and
    /// clears the view so a wrong-host scrollback cannot be shown (#339).
    fn tear_down_interactive_on_target_change(&mut self) {
        if self.terminal.is_some() {
            let sid = self.active_session().id;
            if !self.pending_term_teardown.contains(&sid) {
                self.pending_term_teardown.push(sid);
            }
        }
        self.terminal = None;
        self.pending_term_input = None;
        self.cwd = None;
        if self.mode == AppMode::Interactive {
            self.mode = AppMode::Normal;
            self.selection = None;
            self.mouse_drag = None;
        }
    }

    /// Open the session-selection overlay (F3). Loads the list of saved
    /// sessions from disk into [`session_select_metas`](Self::session_select_metas).
    fn open_session_select(&mut self) {
        match SessionStore::with_default_dir() {
            Ok(store) => match store.list() {
                Ok(metas) if metas.is_empty() => {
                    self.session_select_metas = Vec::new();
                    self.push_message(ChatBlock::System(
                        "No saved sessions found. Sessions are saved automatically every \
                         30s and on exit (Ctrl+Q)."
                            .into(),
                    ));
                }
                Ok(metas) => {
                    self.session_select_metas = metas;
                }
                Err(e) => {
                    self.session_select_metas = Vec::new();
                    self.push_error(format!("Failed to list saved sessions: {e}"));
                }
            },
            Err(e) => {
                self.session_select_metas = Vec::new();
                self.push_error(format!("Failed to init session store: {e}"));
            }
        }
        self.session_select_index = 0;
        self.session_select_visible = true;
    }

    /// Confirm the session selection (Enter): load the full session and apply
    /// it to the active tab — messages, input history, LLM profile, token
    /// stats. If the session was over SSH, the tab switches to password input
    /// and reconnects via the same flow as `!ssh user@host`.
    fn select_session(&mut self) {
        let idx = self.session_select_index;
        self.session_select_visible = false;
        // The overlay can outlive the switch into the fleet (F3, then Ctrl+O
        // on a group): refuse where the restore happens, not only at F3.
        if self.in_fleet() {
            self.fleet_refusal(FleetRefusal::SessionRestore);
            return;
        }

        let meta = match self.session_select_metas.get(idx).cloned() {
            Some(m) => m,
            None => return,
        };
        match SessionStore::with_default_dir() {
            Ok(store) => match store.load(&meta.id) {
                // A fleet dialogue reopens as the fleet layer over its saved
                // composition, never into this tab (#442).
                Ok(Some(session)) if session.fleet.is_some() => {
                    self.restore_fleet(session);
                }
                Ok(Some(session)) => self.apply_loaded_session(session),
                Ok(None) => {
                    self.push_error(format!("Session '{}' no longer exists.", meta.id));
                }
                Err(e) => {
                    self.push_error(format!("Failed to load session: {e}"));
                }
            },
            Err(e) => {
                self.push_error(format!("Failed to init session store: {e}"));
            }
        }
    }

    /// Apply a loaded session to the active tab: messages, input history, LLM
    /// profile, token stats, and — if the session was over SSH — reconnect to
    /// the saved host. A host matching a configured SSH target reconnects via
    /// the Ctrl+O path (password auto-resolved from keyring/env, like the
    /// launcher) and shows the unconfirmed `~alias` until connected; otherwise
    /// the tab switches to `PasswordInput` and keeps its current
    /// `ssh_info`/`target_name` until `TransportChanged` confirms the connect.
    fn apply_loaded_session(&mut self, session: filar_core::Session) {
        // Reset active runtime state before replacing history so stale events
        // from the previous session don't leak into the restored one. This
        // runs on the single-threaded event loop (from `handle_key`), so the
        // read-then-write of `terminal`/`pending_*` below cannot race.
        if let Some(token) = self.cancellation.take() {
            token.cancel();
        }
        self.cancellation = None;
        if let Some(mut confirm) = self.pending_confirm.take() {
            confirm.reply(false);
        }
        if self.terminal.is_some() {
            let sid = self.active_session().id;
            self.pending_term_teardown.push(sid);
        }
        self.mode = AppMode::Normal;
        self.agent_running = false;
        self.awaiting_confirmation = false;
        self.background_activity = false;
        self.streaming = false;
        self.pending_proposal = None;
        self.pending_input = None;
        self.pending_term_input = None;
        self.toggle_interactive = false;
        self.terminal = None;
        self.pending_ssh_password = None;
        self.pending_ssh = None;
        self.pending_ssh_session = None;
        if let Some(handle) = self.pending_ssh_handle.take() {
            handle.abort();
        }
        if let Some(tok) = self.pending_ssh_cancel.take() {
            tok.cancel();
        }
        if let Some(handle) = self.ctrl_o_handle.take() {
            handle.abort();
        }
        if let Some(tok) = self.ctrl_o_cancel.take() {
            tok.cancel();
        }
        self.abandon_pending_connects();
        self.ctrl_o_pending_target = None;
        self.ctrl_o_pending_session_id = None;
        // A swap pending for the replaced context dies with it: the floors
        // are recomputed from what this restore sets up below (#414 review).
        self.ctrl_o_pending_tags = None;
        self.confirm_button_areas.clear();
        self.hovered_button = None;
        self.collapsed_overrides.clear();
        self.selection = None;
        // A replay belongs to the conversation being replaced (#669 review).
        let sid = self.sessions[self.active].id;
        self.replay_runs.remove(&sid);

        self.messages = session.messages;
        // Ratings belong to the replaced history's blocks (#551), and so does
        // their F1 count: ratings are not saved with a session, so a
        // restored one starts from zero rather than showing the old tab's.
        self.block_proposals.clear();
        self.folded_block_proposals.clear();
        self.safety_scores.clear();
        self.pending_proposal_id = None;
        self.risk_ratings = 0;
        self.risk_cost_usd = None;
        // Log details point at the replaced history's blocks (#584).
        self.log_details.clear();
        self.pending_log_details.clear();
        self.log_queries.clear();
        // Restored alongside the context it was folded out of, so reopening a
        // compacted session does not quietly shorten its transcript. Sessions
        // saved before #379 carry none, which is simply an empty archive.
        self.active_session_mut().folded_history = session.folded_history;
        self.message_rev = self.message_rev.wrapping_add(1);
        // A summary still in flight was made from the history this just
        // replaced, so it must not be applied to the restored one (#377).
        self.active_session_mut().pending_compaction = None;
        let e = self.active_session().history_epoch.wrapping_add(1);
        self.active_session_mut().history_epoch = e;
        self.active_session_mut().context_full_notice_shown = false;
        // The restored history is a different context: what the previous one
        // could or could not be reduced to says nothing about it, and keeping
        // the flags would make the first over-threshold request here report
        // that it cannot be compacted (#378).
        self.active_session_mut().compacted_without_relief = false;
        self.active_session_mut().compaction_exhausted = false;
        self.push_message(ChatBlock::System(
            "Session restored — history loaded from disk".into(),
        ));
        self.input_history = session.input_history;
        self.history_pos = None;
        self.tokens_in = session.tokens_in;
        self.tokens_out = session.tokens_out;
        self.cost_usd = session.cost_usd;
        self.per_profile = session.per_profile;
        self.last_served_model = session.last_served_model;
        self.model_per_profile = session.model_per_profile;
        // Compaction state is measured, not saved: it describes the context of
        // the request this tab last sent, which has nothing to do with the
        // history just loaded. Carrying the replaced tab's values over would
        // either report a crossing that never happened or keep a real one
        // suppressed. The first response with usage measures it again.
        self.last_prompt_tokens = None;
        self.context_full_notice_shown = false;
        self.scroll = 0;

        // Resolve LLM profile. Reset to the default when the saved session has
        // no profile, so we don't reuse the replaced tab's profile.
        let default_name = if self.default_profile_name.is_empty() {
            "default".to_string()
        } else {
            self.default_profile_name.clone()
        };
        match session.llm_profile {
            Some(profile) if self.profiles.iter().any(|p| p.name == profile) => {
                self.llm_profile = Some(profile);
            }
            Some(profile) => {
                self.llm_profile = Some(default_name.clone());
                if !profile.is_empty() {
                    self.push_message(ChatBlock::System(format!(
                        "Profile '{}' not found — using '{}'",
                        profile, default_name
                    )));
                }
            }
            None => {
                self.llm_profile = Some(default_name.clone());
            }
        }

        // A restored cluster is resolved only by its configured name. No
        // kubeconfig path, credentials or live client is persisted (#575).
        self.kube = None;
        self.kube_namespace_select = None;
        if let Some(snapshot) = session.kube.clone() {
            self.restore_kube_snapshot(snapshot);
            return;
        }
        // A WinRM tab reconnects by its configured name (#711): host,
        // account and password are resolved again, never read from the file.
        // A target gone from the config leaves the tab on no remote host:
        // the restored conversation must not continue on the previous one
        // (review of #711).
        // A database tab likewise reconnects by name (#724).
        if let Some(name) = session.db.as_deref() {
            if self.db_targets.iter().any(|t| t.name == name) {
                self.connect_db_by_name(name);
            } else {
                self.push_error(format!(
                    "database target '{name}' from the saved session is not configured in \
                     [[db_targets]]; the tab switches to local"
                ));
                self.leave_remote_for_local();
            }
            return;
        }
        // A network tab likewise reconnects by name (#717).
        if let Some(name) = session.net.as_deref() {
            if self.net_targets.iter().any(|t| t.name == name) {
                self.connect_net_by_name(name);
            } else {
                self.push_error(format!(
                    "network target '{name}' from the saved session is not configured in \
                     [[net_targets]]; the tab switches to local"
                ));
                self.leave_remote_for_local();
            }
            return;
        }
        if let Some(name) = session.winrm.as_deref() {
            if self.winrm_targets.iter().any(|t| t.name == name) {
                self.connect_winrm_by_name(name);
            } else {
                self.push_error(format!(
                    "WinRM target '{name}' from the saved session is not configured in \
                     [[winrm_targets]]; the tab switches to local"
                ));
                // `select_host` keeps the current label to give back if the
                // swap fails: it must name the host the tab still runs on.
                self.leave_remote_for_local();
            }
            return;
        }

        // SSH reconnect: parse the saved `ssh_info` and reconnect to the remote
        // host. If it matches a configured SSH target, route through the Ctrl+O
        // connect path so the password is auto-resolved from keyring/env (like
        // the launcher); otherwise fall back to the manual password prompt.
        if let Some((user, host, port)) = session.ssh_info.as_deref().and_then(parse_ssh_info) {
            if let Some(pos) = self
                .ssh_targets
                .iter()
                .position(|t| t.user == user && t.host == host && t.port == port)
            {
                // Mirrors `select_host` for the matched target: show the
                // unconfirmed alias and let the runner resolve the password
                // and connect (falling back to `PasswordNeeded` if none).
                // `ctrl_o_cancel` was already cleared in the reset above.
                self.ctrl_o_selection = Some(pos + 1); // 0 is reserved for "local"
                self.target_name = format!("~{}", self.ssh_targets[pos].name);
                self.ctrl_o_needs_connect = true;
                // Same pending-floor contract as `select_host` (#414 review):
                // the restored target's tags fold from now on, and a release
                // (the tab may have been on a policy host) waits for the
                // reconnect to settle.
                self.ctrl_o_pending_tags = Some(self.ssh_targets[pos].tags.clone());
                self.sync_confirm_mode();
            } else {
                self.pending_ssh = Some((user.clone(), host.clone(), port));
                self.pending_ssh_session = Some(self.sessions[self.active].id);
                // Do not touch `ssh_info`/`target_name` yet: the tab is still
                // on its previous connection until the password is entered and
                // the runner swaps the executor. `TransportChanged` fills both
                // after a successful connect (#287).
                self.input.clear();
                self.cursor_pos = 0;
                self.mode = AppMode::PasswordInput;
                self.push_message(ChatBlock::System(format!(
                    "Enter SSH password for {user}@{host}:{port}"
                )));
            }
        } else {
            self.ssh_info = None;
            self.target_name = session.target.clone();
            self.sync_confirm_mode();
            // A local session restored over a WinRM tab: the WinRM executor
            // is swapped out and its shell deleted (review of #711).
            // The same after a tab left a device for a cluster: its executor
            // was detached and refuses commands (#717 review).
            if self.winrm.is_some()
                || self.net.is_some()
                || self.db.is_some()
                || self.executor_detached
            {
                self.leave_remote_for_local();
            }
        }
    }

    /// Append a message to the history and bump [`message_rev`](Self::message_rev).
    ///
    /// All mutations of `messages` must go through this method (or explicitly
    /// bump `message_rev`) so that [`layout_cache`](Self::layout_cache)
    /// invalidates correctly.
    pub(crate) fn push_message(&mut self, msg: ChatBlock) {
        self.messages.push(msg);
        self.message_rev = self.message_rev.wrapping_add(1);
        // New message invalidates line indices — clear any active selection.
        self.selection = None;
        // Any non-log message breaks a run of identical forwarded log lines.
        self.last_log_text = None;
    }

    /// Push a WARN/ERROR log line (from [`crate::log_layer`]) into the chat as
    /// a `System` block.
    ///
    /// Keeps the chat readable: the line is clamped to a single line no wider
    /// than the chat area, and consecutive identical lines collapse into a
    /// single block with a `… xN` counter instead of repeating.
    pub fn push_system_log(&mut self, line: String) {
        // Chat width for clamping (fallback before the first render).
        let width = if self.chat_area.width > 0 {
            self.chat_area.width as usize
        } else {
            120
        };
        // Clamp to a single line no wider than the chat area. Keeps a burst of
        // a long log line from reflowing the whole chat.
        let clamp = |s: &str| -> String {
            if s.chars().count() > width {
                let keep = width.saturating_sub(1).max(1);
                s.chars().take(keep).collect::<String>() + "…"
            } else {
                s.to_string()
            }
        };

        // Dedup key is the *full* normalized line (untruncated), so distinct
        // long messages that merely share a prefix don't collapse together.
        let normalized: String = line.replace(['\n', '\r'], " ");

        // Collapse a run of identical lines into `… xN`. The rendered string —
        // suffix included — is clamped to the chat width.
        if self.last_log_text.as_deref() == Some(normalized.as_str()) {
            self.last_log_count += 1;
            let count = self.last_log_count;
            if let Some(ChatBlock::System(s)) = self.messages.last_mut() {
                *s = clamp(&format!("{normalized} … x{count}"));
                self.message_rev = self.message_rev.wrapping_add(1);
                self.selection = None;
                return;
            }
        }

        // `push_message` resets `last_log_text`, so set the run state after it.
        self.push_message(ChatBlock::System(clamp(&normalized)));
        self.last_log_text = Some(normalized);
        self.last_log_count = 1;
    }

    /// Append an error message from outside `App` (e.g. runner startup
    /// failures) while still bumping [`message_rev`](Self::message_rev) so
    /// the layout cache invalidates correctly.
    pub fn push_error(&mut self, text: String) {
        self.push_message(ChatBlock::Error(text));
    }

    /// The agent's turn could not even start (no LLM client, unknown
    /// profile): show why and settle the turn like a failed one, so the tab
    /// leaves Thinking and a runbook replay step pauses (#669 review).
    pub fn agent_start_failed(&mut self, text: String) {
        self.push_error(text);
        self.mode = AppMode::Normal;
        self.agent_running = false;
        self.cancellation = None;
        self.replay_turn_ended(None);
    }

    /// Handle a terminal keyboard event.
    /// Quit the application gracefully (Ctrl+Q) from any non-Interactive mode.
    ///
    /// Mirrors the old Ctrl+C quit: a pending confirmation is denied first
    /// (Confirming) and a running agent is cancelled (Thinking) so shutdown is
    /// clean, then `should_quit` triggers teardown + session save in the runner.
    fn quit(&mut self) {
        match self.mode {
            AppMode::Confirming => {
                self.respond_to_confirmation(false);
            }
            AppMode::Thinking => {
                if let Some(ref token) = self.cancellation {
                    token.cancel();
                }
                self.cancellation = None;
            }
            _ => {}
        }
        // Final transcript save before quitting.
        self.save_transcript_silent();
        self.should_quit = true;
    }

    /// Cancel the current work (Ctrl+Z / Ctrl+C) without quitting.
    ///
    /// - Thinking: cancel the running agent (token → `Cancelled` event, partial
    ///   answer stays) and return to Normal.
    /// - Confirming: deny the pending command (stay in the app).
    /// - Other modes: no-op.
    ///
    /// `pub(crate)` so the runner can drive the same path the key handler
    /// does when a runbook generation is in flight (#401).
    pub(crate) fn cancel_work(&mut self) {
        // A runbook generation may be in flight whatever brought the user
        // here: it outlives the export that spawned it, so Ctrl+Z is the
        // one way to stop paying for it (#401). Fire the token and stop —
        // the task acknowledges with `RunbookCancelled` addressed to its
        // own session. Settling here would put the note in whichever tab
        // is active and could overwrite a `RunbookDone` already in flight
        // (review follow-up).
        if let Some(token) = self.runbook_cancel.take() {
            token.cancel();
        }
        match self.mode {
            AppMode::Thinking => {
                if let Some(ref token) = self.cancellation {
                    token.cancel();
                }
                self.cancellation = None;
                self.agent_running = false;
                self.pending_input = None;
                // A summary may still be in flight for this run; the user has
                // just asked for the run to stop, so its result is discarded
                // rather than applied to a history they may now edit (#377).
                self.active_session_mut().pending_compaction = None;
                // Still over the threshold: the next turn compacts instead.
                self.active_session_mut().context_full_notice_shown = false;
                let e = self.active_session().history_epoch.wrapping_add(1);
                self.active_session_mut().history_epoch = e;
                // Another tab's or pane's request stays (#731 review).
                if self.own_pending_ssh().is_some() {
                    self.pending_ssh = None;
                    self.pending_ssh_session = None;
                    self.pending_ssh_password = None;
                }
                self.mode = AppMode::Normal;
                // In the fleet the whole operation stops (#437), and what the
                // hosts answered so far arrives as the command's output once
                // they have wound down.
                let note = if self.in_fleet() {
                    "Cancelled: no queued host starts, running ones get Ctrl-C; \
                     answers so far follow."
                } else {
                    "Cancelled."
                };
                self.push_message(ChatBlock::System(note.into()));
                self.scroll = 0;
            }
            AppMode::Confirming => {
                self.respond_to_confirmation(false);
            }
            _ => {}
        }
    }

    /// The `!ssh` (or restored) connection waiting for a password in the
    /// active session.
    fn own_pending_ssh(&self) -> Option<(String, String, u16)> {
        let sid = self.sessions[self.active].id;
        self.pending_ssh
            .clone()
            .filter(|_| self.pending_ssh_session.is_none_or(|owner| owner == sid))
    }

    /// Session `sid` closes: a connection waiting for a password there will
    /// never get one, and must not keep other tabs waiting.
    fn forget_connection_requests(&mut self, sid: SessionId) {
        if self.pending_ssh_session == Some(sid) {
            self.pending_ssh = None;
            self.pending_ssh_session = None;
            self.pending_ssh_password = None;
        }
        if self.ctrl_o_pending_session_id == Some(sid) {
            self.ctrl_o_pending_session_id = None;
            self.ctrl_o_pending_target = None;
            self.ctrl_o_pending_tags = None;
        }
    }

    /// A Ctrl+O target waits for a password in the active session.
    fn own_password_target(&self) -> bool {
        let sid = self.sessions[self.active].id;
        self.ctrl_o_pending_target.is_some()
            && self.ctrl_o_pending_session_id.is_none_or(|owner| owner == sid)
    }

    /// Paste the system clipboard, if it can be read and has text.
    fn paste_from_clipboard(&mut self) {
        let text = arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .unwrap_or_default();
        if !text.is_empty() {
            self.paste_text(&text);
        }
    }

    /// Paste `text` from the clipboard into the current mode's input.
    ///
    /// - *Normal / Confirming*: insert at cursor position, update [`cursor_pos`].
    ///   Multi-line text has `\n` replaced with space (single-line input field).
    /// - *PasswordInput*: insert masked — same path as typed password characters,
    ///   without logging or entering input history.
    /// - Other modes (Interactive, Thinking): no-op — handled elsewhere.
    pub fn paste_text(&mut self, text: &str) {
        // Nor does a paste reach the panels under another window.
        if self.file_panels.is_some() && self.window_over_panels() {
            return;
        }
        // A panel's masked prompt is on top of everything in the panels: a
        // pasted password goes nowhere else (#826 review).
        if let Some(prompt) = self.file_panels.as_mut().and_then(|fp| fp.prompt.as_mut()) {
            prompt.paste(text);
            return;
        }
        if let Some((_, editor)) = self.file_panels.as_mut().and_then(|fp| fp.editor.as_mut()) {
            editor.paste(text);
            return;
        }
        // Under the file viewer the chat input is not visible (#823).
        if let Some(viewer) = self.file_panels.as_mut().and_then(|fp| fp.viewer.as_mut()) {
            viewer.paste(text);
            return;
        }
        match self.mode {
            AppMode::Normal | AppMode::Confirming => {
                let clean: String = text
                    .chars()
                    .filter(|c| *c != '\r')
                    .map(|c| if c == '\n' { ' ' } else { c })
                    .collect();
                if clean.is_empty() {
                    return;
                }
                // A known command pasted into an empty line is a command,
                // as if typed (#803 review); a pasted path (`/etc/hosts`) or
                // an unknown name stays text for the agent.
                // A palette left over a line that is no command any more is
                // stale: a paste must not land in it (#803 review).
                if self.slash_palette.is_some() && !self.slash_palette_open() {
                    self.slash_palette = None;
                }
                let was_empty = self.input.is_empty();
                let char_count = self.input.chars().count();
                let insert_at = self.cursor_pos.min(char_count);
                let byte_pos = self
                    .input
                    .char_indices()
                    .nth(insert_at)
                    .map(|(i, _)| i)
                    .unwrap_or(self.input.len());
                self.input.insert_str(byte_pos, &clean);
                self.cursor_pos = insert_at + clean.chars().count();
                if was_empty
                    && self.mode == AppMode::Normal
                    && crate::slash::parse(&self.input).is_some_and(|(name, _)| {
                        crate::slash::find(name, &self.slash_aliases).is_some()
                    })
                {
                    self.slash_palette = Some(slash_palette::SlashPalette::default());
                }
            }
            AppMode::PasswordInput => {
                // Same as typing: masked, never logged, never in history.
                let clean: String = text.chars().filter(|c| *c != '\n' && *c != '\r').collect();
                self.input.push_str(&clean);
            }
            _ => {}
        }
    }

    /// Toggle the help overlay on/off. Resets scroll to top when opening.
    pub fn toggle_help_overlay(&mut self) {
        self.help_overlay_visible = !self.help_overlay_visible;
        if self.help_overlay_visible {
            self.help_scroll = 0;
        }
    }

    /// Export subfolder of session `idx`: the group's name in the fleet
    /// layer (#441), otherwise the target's folder (#400).
    fn session_export_dir(&self, idx: usize) -> String {
        let session = &self.sessions[idx];
        match &session.fleet {
            Some(op) => fleet_export_dir_name(op.group_name()),
            // A database tab (#724) exports under its target's name: it has
            // no `ssh_info`, but it is not the local machine.
            None if session.db.is_some() => sanitize_dir_segment(&session.target_name),
            None => export_dir_name(&session.target_name, &session.ssh_info),
        }
    }

    /// The fleet section appended to session `idx`'s export, or `None` for
    /// an ordinary tab (#441).
    fn fleet_export_section(&self, idx: usize) -> Option<String> {
        let session = &self.sessions[idx];
        let op = session.fleet.as_ref()?;
        // The composition as the fleet has it — for a restored one, the saved
        // list with the hosts the config lost still in their places (#442).
        let members: Vec<String> = session
            .fleet_snapshot()
            .map(|s| {
                s.targets
                    .into_iter()
                    .map(|target| target.name().to_string())
                    .collect()
            })
            .unwrap_or_default();
        // Which places of the saved list got no target. Positional, not by
        // name: with duplicate names only the occurrences past the ones
        // `FleetOperation::restore` could fill are gone (review) — it fills
        // them in saved order.
        let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let gone: Vec<bool> = members
            .iter()
            .map(|name| {
                let nth = seen.entry(name.as_str()).or_insert(0);
                *nth += 1;
                let found = op
                    .members()
                    .iter()
                    .filter(|m| m.name() == name.as_str())
                    .count();
                *nth > found
            })
            .collect();
        let skipped: Vec<(String, String)> = session
            .fleet_credentials
            .as_ref()
            .map(|creds| {
                creds
                    .skipped(op)
                    .into_iter()
                    .map(|(host, why)| (host.to_string(), why.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Some(fleet_summary_markdown(
            op.group_name(),
            &members,
            &skipped,
            &gone,
            session.fleet_view.as_ref(),
            session.fleet_status.as_ref(),
        ))
    }

    /// Start saving the current session as a Markdown file.
    ///
    /// Spawns a background task that converts messages to Markdown and writes
    /// the file asynchronously. Progress is reported via `self.save_tx`.
    pub fn start_save(&mut self) {
        // Guard against concurrent saves — separate from overlay visibility
        // so that Esc can hide the overlay while the task completes.
        if self.save_in_flight {
            return;
        }

        self.save_in_flight = true;
        self.save_overlay_visible = true;
        self.save_progress = 0;
        self.save_error = None;
        // A new export is a new runbook story (review follow-up): a
        // Failed/Skipped/Cancelled status from the previous save must not
        // leak into this overlay. `Generating` survives — that runbook is
        // still in flight, and the one-at-a-time guard depends on it.
        if self.runbook_state != Some(RunbookState::Generating) {
            self.runbook_state = None;
        }
        self.runbook_offer = None;
        self.runbook_offer_md = None;

        let Some(ref tx) = self.save_tx else {
            return;
        };

        let session_name = self.sessions[self.active].target_name.clone();
        let ssh_info = self.sessions[self.active].ssh_info.clone();
        // The whole conversation, for the same reason the silent save uses it:
        // an export that drops the turns compaction folded away is a record
        // with a hole in it (#379). Both save paths go through this one
        // accessor so they cannot drift apart.
        let messages = self.full_history();
        // Ratings travel with the snapshot they index (#663).
        let safety = self.export_safety();
        let tx = tx.clone();
        // Resolve the export directory: configured `save_dir`, else CWD.
        let base_dir = self.export_base_dir();
        // One folder per target (#400), decided from the host the tab is on
        // *now*: the sanitized display name, or `local` for local tabs. The
        // fleet layer saves under its group's name (#441), with every host's
        // state appended to the one file.
        let dir_name = self.session_export_dir(self.active);
        let fleet_section = self.fleet_export_section(self.active);
        let target_dir = base_dir.join(&dir_name);
        // Audit-journal link + the tail of this session's records (#700).
        let audit_dir = self.audit_dir.clone();
        let audit_session_id = self.sessions[self.active].id.0.to_string();
        let audit_run_id = self.audit_run_id.clone();

        // Arm the runbook before the save task is spawned (#401): the job
        // carries the same snapshot the `.md` is written from, so the two
        // files can never describe different sessions. The runner starts it
        // only once the `.md` is on disk (`SaveProgress::Done`); an export
        // failure drops it. One generation at a time: a second Ctrl+S while
        // the previous runbook is still in flight exports without one.
        if self.runbook_enabled {
            if self.runbook_state == Some(RunbookState::Generating) {
                self.push_message(ChatBlock::System(
                    "A runbook is already being generated — this export is saved without one."
                        .into(),
                ));
            } else {
                let profile = self
                    .llm_profile
                    .clone()
                    .unwrap_or_else(|| self.default_profile_name.clone());
                let session = &self.sessions[self.active];
                let fleet = session.fleet.as_ref().map(|op| {
                    let mut ids = filar_agent::FleetIdentifiers::from_fleet_targets(
                        op.members().iter().map(|m| m.target()),
                    );
                    // A restored fleet's hosts the config lost are named in
                    // the feed too (#442) — scrubbed like the others.
                    ids.hosts.extend(session.fleet_missing.iter().cloned());
                    ids
                });
                let job = RunbookArmed {
                    session_id: self.sessions[self.active].id,
                    target_dir: target_dir.clone(),
                    messages: messages.clone(),
                    safety: safety.clone(),
                    session_name: session_name.clone(),
                    ssh_info: ssh_info.clone(),
                    profile,
                    fleet,
                };
                // A runbook costs a model call, so it is asked for, not
                // assumed (#481). A session without executed commands would
                // be skipped anyway: no question, the job settles as before.
                if has_executed_commands(&job.messages) {
                    self.runbook_offer = Some(job);
                } else {
                    self.runbook_armed = Some(job);
                }
            }
        }

        tokio::spawn(async move {
            tx.send(SaveProgress::Started).ok();

            // Small delay so the overlay has time to render the 0% state.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;

            // Lazy per-target folder: created on the first save into it (#400).
            if let Err(e) = tokio::fs::create_dir_all(&target_dir).await {
                tx.send(SaveProgress::Error(format!(
                    "Failed to create folder '{dir_name}': {e}"
                )))
                .ok();
                return;
            }

            let filename =
                generate_save_filename(&session_name, &ssh_info, &messages, &target_dir).await;
            let mut md_content =
                messages_to_markdown_rated(&messages, &session_name, &ssh_info, &safety);
            if let Some(section) = &fleet_section {
                md_content.push_str(section);
            }
            // The audit section reads journal files — off the runtime, and
            // best-effort: a journal problem must not fail the export.
            if let Some(dir) = audit_dir {
                let sid = audit_session_id.clone();
                let run = audit_run_id.clone();
                let section = tokio::task::spawn_blocking(move || {
                    crate::audit_view::session_audit_section(
                        &dir,
                        &sid,
                        run.as_deref(),
                        crate::audit_view::EXPORT_TAIL,
                    )
                })
                .await
                .unwrap_or(None);
                if let Some(section) = section {
                    md_content.push_str(&section);
                }
            }

            tx.send(SaveProgress::Writing).ok();

            // Let the progress bar sit at 50% before jumping to 100%.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;

            let filepath = target_dir.join(&filename);

            match tokio::fs::write(&filepath, &md_content).await {
                Ok(_) => {
                    // Show the folder too — the layout is the point (#400).
                    tx.send(SaveProgress::Done(format!("{dir_name}/{filename}")))
                        .ok();
                }
                Err(e) => {
                    tx.send(SaveProgress::Error(format!("Failed to write file: {e}")))
                        .ok();
                }
            }
        });
    }

    /// Called by the runner when a save completes (success or error).
    /// Resets the in-flight guard so a new save can be started.
    ///
    /// TODO(#235): runner must re-show the overlay (`save_overlay_visible = true`)
    /// when Done/Error arrives, so the user sees the result even if they pressed
    /// Esc while the task was still running.
    pub fn finish_save(&mut self) {
        self.save_in_flight = false;
    }

    /// Open the read-only audit-journal viewer (#700): F1, then A.
    ///
    /// The records load in a background task (`spawn_blocking` for the
    /// file I/O) and arrive as [`crate::audit_view::AuditViewMsg::Loaded`].
    /// Without a runner channel (tests) the load runs synchronously.
    pub fn open_audit_view(&mut self) {
        let dir = self
            .audit_dir
            .clone()
            .or_else(|| filar_core::audit::default_dir().ok());
        let Some(dir) = dir else {
            self.push_message(ChatBlock::System(
                "Audit journal directory is unknown on this system.".into(),
            ));
            return;
        };
        let mut view = crate::audit_view::AuditViewer::new(dir.clone());
        // A fresh generation (#700 review): results of tasks started for an
        // earlier opening must not land on this one.
        self.audit_view_generation += 1;
        let generation = self.audit_view_generation;
        view.generation = generation;
        match self.audit_view_tx.clone() {
            Some(tx) => {
                tokio::spawn(async move {
                    let (records, error) = tokio::task::spawn_blocking(move || {
                        crate::audit_view::load_recent(&dir, crate::audit_view::VIEW_RECORD_LIMIT)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        (Vec::new(), Some(format!("audit load task failed: {e}")))
                    });
                    tx.send(crate::audit_view::AuditViewMsg::Loaded {
                        generation,
                        records,
                        error,
                    })
                    .ok();
                });
            }
            None => {
                let (records, error) =
                    crate::audit_view::load_recent(&dir, crate::audit_view::VIEW_RECORD_LIMIT);
                view.records = records;
                view.loading = false;
                view.load_error = error;
            }
        }
        self.audit_view = Some(view);
    }

    /// Apply a viewer load/export result. A result that lands after the
    /// viewer was closed is dropped — there is nothing to update. A result
    /// from an earlier opening (generation mismatch, #700 review) is
    /// dropped too: it must not replace this viewer's records or clear
    /// its in-flight export flag.
    pub fn apply_audit_view_msg(&mut self, msg: crate::audit_view::AuditViewMsg) {
        use crate::audit_view::AuditViewMsg;
        let Some(view) = self.audit_view.as_mut() else {
            return;
        };
        match msg {
            AuditViewMsg::Loaded {
                generation,
                records,
                error,
            } => {
                if generation != view.generation {
                    return;
                }
                view.records = records;
                view.loading = false;
                view.load_error = error;
                view.clamp_scroll();
            }
            AuditViewMsg::Exported { generation, result } => {
                if generation != view.generation {
                    return;
                }
                view.exporting = false;
                view.export_status = Some(match result {
                    Ok(path) => format!("Exported: {path}"),
                    Err(e) => format!("Export failed: {e}"),
                });
            }
        }
    }

    /// Keys of the modal audit-journal viewer (#700). Read-only: nothing
    /// here edits the journal; `e` writes a separate export file.
    fn handle_audit_view_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        // The target-filter input line takes text keys while it is open.
        if self
            .audit_view
            .as_ref()
            .is_some_and(|v| v.target_input.is_some())
        {
            let Some(view) = self.audit_view.as_mut() else {
                return;
            };
            match key.code {
                KeyCode::Esc => view.target_input = None,
                KeyCode::Enter => {
                    if let Some(q) = view.target_input.take() {
                        view.target_query = q.trim().to_string();
                        view.scroll = 0;
                    }
                }
                KeyCode::Backspace => {
                    if let Some(q) = view.target_input.as_mut() {
                        q.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(q) = view.target_input.as_mut() {
                        q.push(c);
                    }
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::F(1) => self.audit_view = None,
            KeyCode::Up | KeyCode::Char('k') => self.scroll_audit_view(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_audit_view(1),
            KeyCode::PageUp => self.scroll_audit_view(-10),
            KeyCode::PageDown => self.scroll_audit_view(10),
            KeyCode::Home => {
                if let Some(view) = self.audit_view.as_mut() {
                    view.scroll = 0;
                }
            }
            KeyCode::End => {
                if let Some(view) = self.audit_view.as_mut() {
                    view.scroll = usize::MAX;
                    view.clamp_scroll();
                }
            }
            // Russian layout: d=в, t=е, e=у.
            KeyCode::Char('d' | 'D' | 'в' | 'В') => {
                if let Some(view) = self.audit_view.as_mut() {
                    view.cycle_decision();
                }
            }
            KeyCode::Char('t' | 'T' | 'е' | 'Е') => {
                if let Some(view) = self.audit_view.as_mut() {
                    view.target_input = Some(view.target_query.clone());
                }
            }
            KeyCode::Char('e' | 'E' | 'у' | 'У') => self.start_audit_export(),
            _ => {}
        }
    }

    /// Scroll the viewer's filtered list, clamped to its bounds.
    fn scroll_audit_view(&mut self, delta: isize) {
        let Some(view) = self.audit_view.as_mut() else {
            return;
        };
        let max = view.filtered().len().saturating_sub(1);
        view.scroll = ((view.scroll as isize).saturating_add(delta).max(0) as usize).min(max);
    }

    /// Export the filtered view to a separate file under `save_dir`
    /// (#700). The journal itself is never written; the records were
    /// masked when the collector journaled them.
    pub fn start_audit_export(&mut self) {
        let base_dir = self.export_base_dir();
        let Some(view) = self.audit_view.as_mut() else {
            return;
        };
        if view.exporting || view.loading {
            return;
        }
        let records: Vec<filar_core::audit::AuditRecord> =
            view.filtered().into_iter().cloned().collect();
        if records.is_empty() {
            view.export_status = Some("Nothing to export with the current filters.".into());
            return;
        }
        match self.audit_view_tx.clone() {
            Some(tx) => {
                view.exporting = true;
                view.export_status = None;
                let generation = view.generation;
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::audit_view::export_records(&base_dir, &records)
                    })
                    .await
                    .map_err(|e| format!("audit export task failed: {e}"))
                    .and_then(|r| r)
                    .map(|p| p.display().to_string());
                    tx.send(crate::audit_view::AuditViewMsg::Exported { generation, result })
                        .ok();
                });
            }
            None => {
                let result = crate::audit_view::export_records(&base_dir, &records)
                    .map(|p| p.display().to_string());
                view.export_status = Some(match result {
                    Ok(path) => format!("Exported: {path}"),
                    Err(e) => format!("Export failed: {e}"),
                });
            }
        }
    }

    /// Whether the save overlay is animating its runbook bar right now (#409).
    ///
    /// True while the overlay is visible and the runbook's LLM call is in
    /// flight: the indeterminate bar needs frames, so the runner's render
    /// tick keeps ticking until the runbook settles. A hidden overlay needs
    /// none, and after a terminal state the TUI returns to event-driven
    /// redraws (idle CPU stays at zero).
    pub fn runbook_bar_animating(&self) -> bool {
        self.save_overlay_visible && self.runbook_state == Some(RunbookState::Generating)
    }

    /// Hand the armed runbook job to the runner, or settle it here (#401).
    ///
    /// Called once the export's `.md` is on disk. A session with no approved
    /// commands folds into nothing worth calling an LLM for — the issue is
    /// explicit that it is skipped without a request — so the job is dropped,
    /// the state settles on `Skipped`, and the tab's feed says why.
    pub fn take_runbook_job(&mut self) -> Option<RunbookArmed> {
        let armed = self.runbook_armed.take()?;
        if !has_executed_commands(&armed.messages) {
            self.runbook_state = Some(RunbookState::Skipped);
            if let Some(idx) = self.find_session_idx(armed.session_id) {
                self.sessions[idx].messages.push(ChatBlock::System(
                    "Runbook not created: the session has no executed commands to fold into a procedure.".into(),
                ));
                self.sessions[idx].message_rev = self.sessions[idx].message_rev.wrapping_add(1);
            }
            return None;
        }
        Some(armed)
    }

    /// Answer the save overlay's "create a runbook?" question (#481).
    ///
    /// `yes` arms the job captured at Ctrl+S. If its `.md` is already on
    /// disk, the runner is asked to start it now
    /// ([`SaveProgress::RunbookRequested`]); otherwise the export's `Done`
    /// starts it as usual. `no` drops the job: the export stays, and no
    /// model call is made. Without a pending question this does nothing.
    pub fn answer_runbook_offer(&mut self, yes: bool) {
        let Some(job) = self.runbook_offer.take() else {
            return;
        };
        let written = self.runbook_offer_md.take();
        if !yes {
            return;
        }
        self.runbook_armed = Some(job);
        if let Some(md) = written {
            if let Some(tx) = &self.save_tx {
                tx.send(SaveProgress::RunbookRequested(md)).ok();
            }
        }
    }

    /// Apply the outcome of a runbook generation (#401): overlay status, a
    /// note in the owning tab's feed, and the call's cost.
    ///
    /// `usage` is charged even on failure — a call that produced a too-short
    /// reply was still billed (#377 precedent). The note goes to the tab the
    /// export belonged to, which may no longer be the active one; a since
    /// closed tab changes nothing but the state.
    pub fn finish_runbook(
        &mut self,
        sid: SessionId,
        outcome: std::result::Result<String, String>,
        usage: Option<filar_agent::TokenUsage>,
        profile: String,
    ) {
        self.runbook_cancel = None;
        let (state, note) = match &outcome {
            Ok(path) => (RunbookState::Saved, format!("Runbook saved to {path}")),
            Err(e) => (
                RunbookState::Failed,
                format!("Runbook not generated ({e}). The session export is saved."),
            ),
        };
        self.runbook_state = Some(state);
        if let Some(idx) = self.find_session_idx(sid) {
            if let Some(u) = usage {
                self.record_summary_usage_for(idx, &u, profile);
            }
            self.sessions[idx].messages.push(ChatBlock::System(note));
            self.sessions[idx].message_rev = self.sessions[idx].message_rev.wrapping_add(1);
        }
    }

    /// Settle a runbook generation the user stopped with Ctrl+Z (#401).
    ///
    /// The task acknowledges the stop through the channel; this puts the
    /// note in the session the job was armed from — the user may be in
    /// another tab by now — and clears the in-flight token. The `.md` is
    /// untouched: the stop is the runbook's, never the export's.
    pub fn finish_runbook_cancelled(&mut self, sid: SessionId) {
        self.runbook_cancel = None;
        self.runbook_state = Some(RunbookState::Cancelled);
        if let Some(idx) = self.find_session_idx(sid) {
            self.sessions[idx].messages.push(ChatBlock::System(
                "Runbook generation cancelled — the session export is saved.".into(),
            ));
            self.sessions[idx].message_rev = self.sessions[idx].message_rev.wrapping_add(1);
        }
    }

    /// Silently save the transcript for the active session (Explain mode only).
    ///
    /// No overlay, no progress bar. Skips if:
    /// - `transcript_path` is not set (not in Explain mode or not yet initialized)
    /// - `save_in_flight` is true (manual Ctrl+S in progress)
    /// - `transcript_saving` is true (a silent save is already in flight)
    ///
    /// On error: warns in the log and shows a feed warning once per session.
    pub fn save_transcript_silent(&mut self) {
        // Only if transcript path is set (Explain mode was entered).
        let path = match self.sessions[self.active].transcript_path.clone() {
            Some(p) => p,
            None => return,
        };

        // Skip if manual save or silent save is in flight.
        if self.save_in_flight || self.sessions[self.active].transcript_saving {
            return;
        }

        let Some(ref tx) = self.save_tx else {
            return;
        };

        let sid = self.sessions[self.active].id;
        // The whole conversation, not the compacted context: an audit trail
        // with a hole where the head used to be is worth little, and the
        // transcript must not depend on whether compaction happened (#379).
        let messages = self.full_history();
        let safety = self.export_safety();
        let session_name = self.sessions[self.active].target_name.clone();
        let ssh_info = self.sessions[self.active].ssh_info.clone();

        // #358: if Explain was entered before any user message, the path has no
        // topic segment — upgrade the filename once a topic becomes available
        // (new file; old empty-topic path is left unused). Compare via
        // `.{topic}.` marker so a fresh timestamp does not rewrite every save.
        let path = if let Some(topic) = topic_slug_from_messages(&messages) {
            let current_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let topic_marker = format!(".{topic}.");
            if current_name.contains(&topic_marker) {
                path
            } else {
                let desired = transcript_filename(&session_name, &ssh_info, &messages);
                let base = path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.export_base_dir());
                let new_path = base.join(&desired);
                self.sessions[self.active].transcript_path = Some(new_path.clone());
                new_path
            }
        } else {
            path
        };

        self.sessions[self.active].transcript_saving = true;
        let tx = tx.clone();

        tokio::spawn(async move {
            // The per-target folder is created lazily on the first write into
            // it (#400); the transcript may well be that first write.
            if let Some(parent) = path.parent() {
                if let Err(e) = tokio::fs::create_dir_all(parent).await {
                    tracing::warn!(path = %parent.display(), error = %e, "transcript folder create failed");
                    tx.send(SaveProgress::TranscriptDone(
                        sid,
                        Some(format!("cannot create {}: {e}", parent.display())),
                    ))
                    .ok();
                    return;
                }
            }
            let md = messages_to_markdown_rated(&messages, &session_name, &ssh_info, &safety);
            let result = tokio::fs::write(&path, &md).await;
            match result {
                Ok(()) => {
                    tx.send(SaveProgress::TranscriptDone(sid, None)).ok();
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "transcript write failed");
                    tx.send(SaveProgress::TranscriptDone(sid, Some(e.to_string())))
                        .ok();
                }
            }
        });
    }

    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{KeyCode, KeyModifiers};

        // Helper: check if key is Ctrl+<english_char>, considering Russian layout.
        // On Russian ЙЦУКЕН layout, physical keys produce different characters.
        let is_ctrl =
            |c: char| key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char(c);
        // Map English Ctrl shortcuts to both English and Russian layout chars.
        // Russian equivalents (ЙЦУКЕН): T=е, C=с, A=ф, D=в, Y=н, N=т, P=з,
        // Q=й, Z=я, W=ц, V=м
        let ctrl_key = |en: char, ru: char| is_ctrl(en) || is_ctrl(ru);

        // Alt+arrow moves the keys to the other pane of a split (#731) — out
        // of a confirmation, a password entry or a terminal too: those belong
        // to their pane.
        if self.handle_pane_focus_key(&key) {
            return;
        }

        // When the save overlay is visible, only ESC is processed for closing —
        // all other keys (including F1, Ctrl+S, global hotkeys) are consumed.
        if self.save_overlay_visible {
            // The runbook question (#481): y/n, also on the Russian layout
            // (н/т). Esc answers "no" and closes, as it closes any overlay.
            let asking = self.runbook_offer.is_some();
            match key.code {
                KeyCode::Esc => {
                    self.answer_runbook_offer(false);
                    self.save_overlay_visible = false;
                }
                KeyCode::Char('y' | 'Y' | 'н' | 'Н') if asking => self.answer_runbook_offer(true),
                KeyCode::Char('n' | 'N' | 'т' | 'Т') if asking => {
                    self.answer_runbook_offer(false)
                }
                _ => {}
            }
            return;
        }

        // The replay-plan preview (#668) is modal: it takes every key.
        if self.replay_preview.is_some() {
            self.handle_replay_preview_key(key);
            return;
        }

        // The step window of a runbook replay (#669) takes the keys while it
        // is shown; Esc hides it to talk to the agent.
        // Ctrl/Alt chords pass through (Ctrl+S still saves, Ctrl+Q quits).
        if self.replay_window_active()
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.handle_replay_window_key(key);
            return;
        }

        // Namespace selection is modal: discovery must not leak late results
        // after Esc, and global overlays must not steal its navigation (#575).
        if self.kube_namespace_select.is_some() {
            match key.code {
                KeyCode::Esc => {
                    if let Some(select) = self.kube_namespace_select.take() {
                        if select.loading {
                            let next = self.next_kube_id();
                            if let Some(session) = self
                                .sessions
                                .iter_mut()
                                .find(|session| session.id == select.session_id)
                            {
                                if let Some(kube) = session.kube.as_mut() {
                                    kube.connection_id = next;
                                }
                            }
                        }
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(select) = self.kube_namespace_select.as_mut() {
                        select.index = select.index.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(select) = self.kube_namespace_select.as_mut() {
                        if select.index + 1 < select.namespaces.len() {
                            select.index += 1;
                        }
                    }
                }
                KeyCode::Enter => {
                    let Some(select) = self.kube_namespace_select.clone() else {
                        return;
                    };
                    if select.loading {
                        return;
                    }
                    let Some(namespace) = select.namespaces.get(select.index).cloned() else {
                        return;
                    };
                    self.kube_namespace_select = None;
                    if select.needs_connect {
                        let Some(target) = self.kube.as_ref().map(|kube| kube.target.clone())
                        else {
                            return;
                        };
                        self.queue_kube_connection(target, Some(namespace));
                    } else {
                        if let Some(kube) = self.kube.as_mut() {
                            kube.namespace = Some(namespace.clone());
                        }
                        self.push_message(ChatBlock::System(format!(
                            "Kubernetes namespace: {namespace}"
                        )));
                    }
                }
                _ => {}
            }
            return;
        }

        // The "password in the chat" window is modal (#752).
        if self.pending_chat_password.is_some() {
            self.handle_chat_password_key(key);
            return;
        }

        // The debug-container confirmation is modal (#576).
        if self.debug_proposal.is_some() {
            self.handle_debug_proposal_key(key);
            return;
        }

        // The pod chooser is modal too (#565).
        if self.kube_pod_select.is_some() {
            self.handle_pod_select_key(key);
            return;
        }

        // The audit-journal viewer is modal (#700): read-only, it takes
        // every key while open, F1 and Esc close it.
        if self.audit_view.is_some() {
            self.handle_audit_view_key(key);
            return;
        }

        // F1 toggles the help overlay — except in PasswordInput where
        // the overlay would steal Esc from the password-cancel flow.
        if key.code == KeyCode::F(1) && self.mode != AppMode::PasswordInput {
            self.toggle_help_overlay();
            return;
        }

        // F2 toggles Explain (safe mode) — same availability as F1.
        // Intercepted before mode-specific handling so it works in Interactive
        // mode too (doesn't get sent to the terminal as \x1bOQ).
        // In the file editor F2 saves, as in mc (#825).
        if key.code == KeyCode::F(2)
            && self.mode != AppMode::PasswordInput
            && !self.editing_file()
        {
            self.toggle_explain_mode();
            return;
        }

        // F3 toggles the session-selection overlay — same availability as F1/F2,
        // except over the file panels, where it views a file (#823).
        if key.code == KeyCode::F(3)
            && self.mode != AppMode::PasswordInput
            && self.file_panels.is_none()
        {
            if self.in_fleet() && !self.session_select_visible {
                self.fleet_refusal(FleetRefusal::SessionRestore);
                return;
            }
            if self.session_select_visible {
                self.session_select_visible = false;
            } else {
                self.open_session_select();
            }
            return;
        }

        // When the help overlay is visible, only navigation and close keys
        // are processed; all other keys are consumed.
        if self.help_overlay_visible {
            match key.code {
                KeyCode::Esc => self.help_overlay_visible = false,
                // F1 → Audit (#700): the read-only journal viewer.
                KeyCode::Char('a' | 'A' | 'ф' | 'Ф') => {
                    self.help_overlay_visible = false;
                    self.open_audit_view();
                }
                KeyCode::PageDown | KeyCode::Down => {
                    self.help_scroll = self.help_scroll.saturating_add(1);
                }
                KeyCode::PageUp | KeyCode::Up => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                }
                KeyCode::Home => self.help_scroll = 0,
                KeyCode::End => self.help_scroll = u16::MAX,
                _ => {}
            }
            return;
        }

        // A copy asks whether to replace an existing file (#536). Asked over
        // everything, panels open or not: the copy waits for the answer.
        if self.copy_question_due() {
            use filar_transport::OverwriteDecision as D;
            let decision = match key.code {
                KeyCode::Char('o' | 'O' | 'щ' | 'Щ') => Some(D::Overwrite),
                KeyCode::Char('s' | 'S' | 'ы' | 'Ы') => Some(D::Skip),
                KeyCode::Char('a' | 'A' | 'ф' | 'Ф') => Some(D::OverwriteAll),
                KeyCode::Char('n' | 'N' | 'т' | 'Т') => Some(D::SkipAll),
                // Only Esc cancels: `c` copies in the panels, a reflex must
                // not stop a running copy (#543 review).
                KeyCode::Esc => Some(D::Cancel),
                _ => None,
            };
            if let Some(d) = decision {
                self.answer_overwrite(d);
            }
            return;
        }

        // File panels (Ctrl+G, #535): open from the agent prompt; while open
        // they take every key except the host overlay they opened (Ctrl+O).
        if self.file_panels.is_some() && !self.host_select_visible {
            self.file_panels_key(key);
            return;
        }
        if ctrl_key('g', 'п')
            && self.mode == AppMode::Normal
            && !self.host_select_visible
            && !self.path_picker_visible
            && !self.session_select_visible
        {
            self.open_file_panels();
            return;
        }

        // Ctrl+V — paste from clipboard. Active in Normal, Confirming, and
        // PasswordInput modes. Interactive mode pastes into the PTY in its own
        // key handler (#494); in Thinking mode, the agent is running — no paste.
        if ctrl_key('v', 'м')
            && matches!(
                self.mode,
                AppMode::Normal | AppMode::Confirming | AppMode::PasswordInput
            )
        {
            self.paste_from_clipboard();
            return;
        }

        // Ctrl+L — cycle LLM profiles for this session.
        if ctrl_key('l', 'д') && self.mode == AppMode::Normal && !self.profiles.is_empty() {
            let current = self.llm_profile.as_deref();
            let idx = match self
                .profiles
                .iter()
                .position(|p| Some(p.name.as_str()) == current)
            {
                Some(i) => (i + 1) % self.profiles.len(),
                // First Ctrl+L: start from the default profile, not the last one.
                None => self
                    .profiles
                    .iter()
                    .position(|p| p.name == self.default_profile_name)
                    .unwrap_or(0),
            };
            self.switch_llm_profile(idx);
            return;
        }

        // Ctrl+O — open host selection overlay.
        if ctrl_key('o', 'щ') && self.mode == AppMode::Normal && !self.host_select_visible {
            self.host_select_for_panel = None;
            self.open_host_select();
            return;
        }

        // When the host-selection overlay is visible, only overlay keys are
        // processed; printable characters feed the substring search (#415).
        if self.host_select_visible {
            match key.code {
                KeyCode::Esc => {
                    // First Esc clears an active search/tag filter, second
                    // closes the overlay (#415).
                    if !self.host_select_query.is_empty() || self.host_select_tag_filter.is_some() {
                        self.host_select_query.clear();
                        self.host_select_tag_filter = None;
                        self.host_select_ensure_visible();
                    } else {
                        self.host_select_visible = false;
                        self.host_select_for_panel = None;
                    }
                }
                KeyCode::Up => self.host_select_move(-1),
                KeyCode::Down => self.host_select_move(1),
                KeyCode::Tab => self.host_select_cycle_tag(true),
                KeyCode::BackTab => self.host_select_cycle_tag(false),
                KeyCode::Backspace => {
                    if self.host_select_query.pop().is_some() {
                        self.host_select_ensure_visible();
                    }
                }
                KeyCode::Enter => self.select_host(),
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.host_select_query.push(c);
                    self.host_select_ensure_visible();
                }
                _ => {}
            }
            return;
        }

        // In-TUI path picker (#351): navigate directories on the active target.
        if self.path_picker_visible {
            if self.path_picker_source == runbook_replay::PickerSource::Runbooks {
                self.handle_runbook_picker_key(key);
                return;
            }
            let list_size = self.path_picker_entries.len();
            match key.code {
                KeyCode::Esc => self.close_path_picker(),
                // Tab lists the runbooks instead (#668).
                KeyCode::Tab => self.toggle_picker_source(),
                KeyCode::Up | KeyCode::Char('k') => {
                    self.path_picker_index = self.path_picker_index.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.path_picker_index + 1 < list_size {
                        self.path_picker_index += 1;
                    }
                }
                KeyCode::Enter => self.path_picker_activate(),
                // A second `/` types a literal one (#670): `//var/log` reads
                // `/var/log`. The overlay closes and the input under it is
                // as it was, so the slash lands where the picker opened.
                KeyCode::Char('/')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.close_path_picker();
                    // An edit, like any typed character: Down must not bring
                    // the recalled line back over it (review).
                    self.history_pos = None;
                    self.insert_char('/');
                }
                // `a` picks a folder (#483), also on the Russian layout.
                KeyCode::Char('a' | 'A' | 'ф' | 'Ф') => self.path_picker_pick_folder(),
                _ => {}
            }
            return;
        }

        // When the session-selection overlay is visible, only navigation and
        // select/cancel keys are processed; all other keys are consumed.
        if self.session_select_visible {
            let list_size = self.session_select_metas.len();
            match key.code {
                KeyCode::Esc => {
                    self.session_select_visible = false;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.session_select_index = self.session_select_index.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.session_select_index + 1 < list_size {
                        self.session_select_index += 1;
                    }
                }
                KeyCode::Enter => {
                    self.select_session();
                }
                _ => {}
            }
            return;
        }

        // The slash palette (#725) takes its keys before the side panel and
        // the Normal-mode editing; anything it leaves goes on as usual.
        if self.mode == AppMode::Normal && self.handle_slash_palette_key(&key) {
            return;
        }

        // Side panel (#431): ^J, and Esc/Up/Down while it is open. After
        // the overlays, so an overlay's Esc stays the overlay's. A canary
        // stage window's host picker comes first (#705 review).
        let stage_pick_key = self.mode == AppMode::Confirming
            && matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('ч')
            )
            && self
                .pending_confirm
                .as_ref()
                .is_some_and(|p| p.stage.as_ref().is_some_and(|s| s.excluded.len() > 1));
        if !stage_pick_key && self.handle_side_panel_key(&key) {
            return;
        }

        // Fleet layer (#432): single-host features are refused, not run on
        // whatever executor happens to be around.
        if self.handle_fleet_key(&key) {
            return;
        }
        // A tab mid-switch still runs on its old executor (#433).
        if self.handle_pod_tab_key(&key)
            || self.handle_pod_connecting_key(&key)
            || self.handle_connecting_key(&key)
        {
            return;
        }

        // Ctrl+K — compact the history on request, without waiting for the
        // threshold (#377). ЙЦУКЕН: K = л.
        if ctrl_key('k', 'л') && self.mode == AppMode::Normal {
            self.request_manual_compaction();
            return;
        }

        // Ctrl+S — save current session as Markdown.
        if ctrl_key('s', 'ы') && self.mode == AppMode::Normal {
            self.start_save();
            return;
        }

        // Ctrl+Shift+F / Ctrl+Shift+D — in-TUI file/folder picker (#344, #351).
        // Not in a pod tab: the picker would list the local disk under the
        // pod's name (#565 review).
        if self.mode == AppMode::Normal && !self.in_pod_tab() {
            let ctrl_shift_key = |en: char, ru: char| {
                key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                    && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&en) || c == ru)
            };
            // A picker asked for by hand is a file picker, not a pending
            // `/runbook` (#804 review); the command re-arms it after this.
            if ctrl_shift_key('f', 'а') {
                self.pending_runbook_open = None;
                self.pending_path_picker = Some(crate::path_picker::PathPickerKind::File);
                return;
            }
            if ctrl_shift_key('d', 'в') {
                self.pending_runbook_open = None;
                self.pending_path_picker = Some(crate::path_picker::PathPickerKind::Folder);
                return;
            }
        }

        // Global control hotkeys — active in every mode EXCEPT Interactive, where
        // all keys (including ^Q/^Z/^C) are forwarded to the remote PTY.
        //
        // Quit is ^Q. Cancel is ^Z or ^C (with Russian-layout equivalents), so
        // the key promised by the Thinking hint performs the same CancelWork.
        if self.mode != AppMode::Interactive {
            if ctrl_key('q', 'й') {
                self.quit();
                return;
            }
            if ctrl_key('z', 'я') || ctrl_key('c', 'с') {
                self.cancel_work();
                return;
            }
            // Ctrl+arrows — two panes in the tab (#728).
            if self.handle_split_key(&key) {
                return;
            }
            // Tab navigation — active in all non-Interactive modes.
            if ctrl_key('n', 'т') {
                self.new_tab();
                return;
            }
            if ctrl_key('w', 'ц') {
                // Ctrl+W closes the active tab (if > 1; last tab quits).
                self.close_tab();
                return;
            }
            if key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::CONTROL) {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.prev_tab();
                } else {
                    self.next_tab();
                }
                return;
            }
            if key.code == KeyCode::BackTab {
                self.prev_tab();
                return;
            }
            // Ctrl+PageDown / Ctrl+PageUp — alternative tab switching.
            if key.code == KeyCode::PageDown && key.modifiers.contains(KeyModifiers::CONTROL) {
                self.next_tab();
                return;
            }
            if key.code == KeyCode::PageUp && key.modifiers.contains(KeyModifiers::CONTROL) {
                self.prev_tab();
                return;
            }
            // Ctrl+1..9 — direct tab switch.
            if let KeyCode::Char(c) = key.code {
                if key.modifiers.contains(KeyModifiers::CONTROL) && ('1'..='9').contains(&c) {
                    let idx = (c as u8 - b'1') as usize + 1;
                    self.switch_to_tab(idx);
                    return;
                }
            }
        }

        match self.mode {
            AppMode::Normal => match key.code {
                KeyCode::Enter => {
                    let text = self.input.trim().to_string();
                    // A password typed into the chat (#752): hold the message
                    // back and ask before anything is sent, stored or saved
                    // to the input history. `!` commands go to the user's own
                    // shell and are not intercepted.
                    if !text.is_empty() && !text.starts_with('!') {
                        let found = crate::chat_password::detect(&text);
                        if !found.is_empty() {
                            self.pending_chat_password =
                                Some(PendingChatPassword { text, found });
                            return;
                        }
                    }
                    if !text.is_empty() {
                        // Save to input history (skip duplicates).
                        if self.input_history.last() != Some(&text) {
                            self.input_history.push(text.clone());
                        }
                        self.history_pos = None;
                        if let Some(stripped) = text.strip_prefix('!') {
                            // A cluster tab has no shell; a pod tab runs `!`
                            // in its pod like an SSH tab on its host (#565).
                            if self.in_cluster_tab() {
                                self.input.clear();
                                self.cursor_pos = 0;
                                self.refuse_kube_shell();
                                return;
                            }
                            let cmd = stripped.trim().to_string();
                            // `!enable` in a network tab (#717): an explicit
                            // request for privileged mode, carried out by the
                            // runner with the secret from the store — never
                            // sent to the device as typed.
                            if self.in_net_tab() && cmd.eq_ignore_ascii_case("enable") {
                                self.input.clear();
                                self.cursor_pos = 0;
                                self.request_net_enable();
                                return;
                            }
                            if !cmd.is_empty() {
                                // Check if this is an SSH connection command.
                                if let Some((user, host, port)) = parse_ssh_command(&cmd) {
                                    self.pending_ssh = Some((user.clone(), host.clone(), port));
                                    self.pending_ssh_session =
                                        Some(self.sessions[self.active].id);
                                    // Update session ssh_info immediately so
                                    // spawn_agent sees the correct is_local/ssh_info
                                    // even before TransportChanged arrives.
                                    self.ssh_info = Some(format!("{user}@{host}:{port}"));
                                    // A host matching a configured, policy-tagged
                                    // target folds its floor at once — but only
                                    // upward: the old transport keeps running
                                    // until the swap's `TransportChanged`, so
                                    // this clamp must not release an existing
                                    // floor. No pending floor is armed here
                                    // (unlike Ctrl+O): `ssh_info` above is
                                    // already the new target, so later syncs
                                    // recompute from it anyway (#414 review).
                                    let tags = self.active_ssh_tags();
                                    let fold = self.confirm_mode_for_tags(&tags);
                                    self.confirm_mode = self.confirm_mode.strictest(fold);
                                    self.push_message(ChatBlock::System(format!(
                                        "Connecting to {user}@{host}:{port} via SSH. \
                                         Press Ctrl+P to enter the password."
                                    )));
                                    self.scroll = 0;
                                    self.input.clear();
                                    self.cursor_pos = 0;
                                    // Stay in Normal mode — user needs to press Ctrl+P.
                                } else if is_interactive_command(&cmd) {
                                    // Block interactive commands — they hang the executor.
                                    self.push_message(ChatBlock::System(format!(
                                        "Interactive command '{cmd}' is not supported in shell escape. \
                                         Use Ctrl+T to enter interactive terminal mode."
                                    )));
                                    self.scroll = 0;
                                    self.input.clear();
                                    self.cursor_pos = 0;
                                } else {
                                    // Regular shell escape.
                                    self.push_message(ChatBlock::Command {
                                        command: cmd,
                                        explanation: filar_core::SHELL_ESCAPE_EXPLANATION.into(),
                                        output: None,
                                        approved: true,
                                        tool: None,
                                    });
                                    self.scroll = 0;
                                    self.input.clear();
                                    self.cursor_pos = 0;
                                    self.begin_agent_request(text);
                                }
                            }
                        } else {
                            self.push_message(ChatBlock::User(text.clone()));
                            self.scroll = 0;
                            self.input.clear();
                            self.cursor_pos = 0;
                            self.begin_agent_request(text);
                        }
                    } else {
                        // An empty Enter brings back a hidden replay window (#669).
                        self.reopen_replay_window();
                    }
                }
                _ if ctrl_key('t', 'е') => {
                    // A pod tab has a terminal in its pod (#577); a cluster
                    // tab has no shell at all.
                    if self.in_cluster_tab() {
                        self.refuse_kube_shell();
                        return;
                    }
                    if self.in_winrm_tab() {
                        self.refuse_winrm_action(winrm_tab::WINRM_TERMINAL_REFUSAL);
                        return;
                    }
                    if self.in_net_tab() {
                        self.refuse_net_action(net_tab::NET_TERMINAL_REFUSAL);
                        return;
                    }
                    if self.in_db_tab() {
                        self.refuse_db_action(db_tab::DB_TERMINAL_REFUSAL);
                        return;
                    }
                    if self.refuse_detached_terminal() {
                        return;
                    }
                    if self.in_pod_tab() && self.pod_agent_target().is_none() {
                        self.push_message(ChatBlock::System(format!(
                            "Под {} ещё подключается: терминал откроется после подключения.",
                            self.target_name
                        )));
                        return;
                    }
                    // If the active session already has a live terminal,
                    // show it instead of creating a new one.
                    if self.terminal.is_some() {
                        self.show_interactive_view();
                    } else {
                        self.toggle_interactive = true;
                    }
                }
                _ if ctrl_key('p', 'з') => {
                    // Enter secure password input mode.
                    self.input.clear();
                    self.cursor_pos = 0;
                    self.mode = AppMode::PasswordInput;
                    // If there's a pending SSH connection, show a hint.
                    if let Some((user, host, port)) = self.own_pending_ssh() {
                        self.push_message(ChatBlock::System(format!(
                            "Enter SSH password for {user}@{host}:{port}"
                        )));
                        self.scroll = 0;
                    }
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    // Any char input cancels history browsing.
                    self.history_pos = None;
                    // `/` with the picker queued but not yet open (both keys
                    // in one batch) is the same `//` as in the overlay (#670).
                    if c == '/' && self.pending_path_picker.take().is_some() {
                        self.insert_char('/');
                    // `/` in an empty line opens the command palette (#725);
                    // inside text it stays the path picker (below).
                    } else if c == '/' && self.input.is_empty() {
                        self.open_slash_palette();
                    // In the fleet `/` is just a character: the picker
                    // browses one host (#432).
                    // Nor in a pod tab: the picker reads the local disk (#565).
                    } else if c == '/'
                        && !self.in_fleet()
                        && !self.in_pod_tab()
                        && crate::path_picker::path_token_starts_at_cursor(
                            &self.input,
                            self.cursor_pos,
                        )
                    {
                        self.pending_runbook_open = None;
                        self.pending_path_picker = Some(crate::path_picker::PathPickerKind::File);
                    } else {
                        self.insert_char(c);
                    }
                }
                KeyCode::Backspace => {
                    self.history_pos = None;
                    self.backspace_at_cursor();
                }
                KeyCode::Delete => {
                    self.delete_at_cursor();
                }
                KeyCode::Left => {
                    self.cursor_pos = self.cursor_pos.saturating_sub(1);
                }
                KeyCode::Right => {
                    let char_count = self.input.chars().count();
                    self.cursor_pos = (self.cursor_pos + 1).min(char_count);
                }
                KeyCode::Up => {
                    // Browse input history (older).
                    if !self.input_history.is_empty() {
                        if self.history_pos.is_none() {
                            self.saved_input = self.input.clone();
                        }
                        let new_pos = match self.history_pos {
                            None => 0,
                            Some(pos) => (pos + 1).min(self.input_history.len() - 1),
                        };
                        self.history_pos = Some(new_pos);
                        let idx = self.input_history.len() - 1 - new_pos;
                        self.input = self.input_history[idx].clone();
                        self.cursor_pos = self.input.chars().count();
                    }
                }
                KeyCode::Down => {
                    // Browse input history (newer).
                    if let Some(pos) = self.history_pos {
                        if pos == 0 {
                            self.history_pos = None;
                            self.input = self.saved_input.clone();
                            self.cursor_pos = self.input.chars().count();
                        } else {
                            self.history_pos = Some(pos - 1);
                            let idx = self.input_history.len() - pos;
                            self.input = self.input_history[idx].clone();
                            self.cursor_pos = self.input.chars().count();
                        }
                    }
                }
                KeyCode::Home => {
                    self.cursor_pos = 0;
                }
                KeyCode::End => {
                    if self.input.is_empty() {
                        self.scroll = 0;
                    } else {
                        self.cursor_pos = self.input.chars().count();
                    }
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_add(5);
                    self.clamp_scroll();
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_sub(5);
                }
                _ => {}
            },
            AppMode::Thinking => {
                if key.code == KeyCode::PageUp {
                    self.scroll = self.scroll.saturating_add(5);
                    self.clamp_scroll();
                }
                if key.code == KeyCode::PageDown {
                    self.scroll = self.scroll.saturating_sub(5);
                }
                if key.code == KeyCode::End {
                    self.scroll = 0;
                }
            }
            AppMode::Confirming => match key.code {
                KeyCode::Enter => {
                    // Enter activates the selected button (default Deny — safe).
                    self.respond_to_confirmation(self.confirm_selected);
                }
                KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                    // Toggle between Approve and Deny.
                    self.confirm_selected = !self.confirm_selected;
                }
                KeyCode::Char('a')
                | KeyCode::Char('y')
                | KeyCode::Char('e')
                | KeyCode::Char('ф')
                | KeyCode::Char('н')
                | KeyCode::Char('у') => {
                    self.respond_to_confirmation(true);
                }
                KeyCode::Char('d')
                | KeyCode::Char('n')
                | KeyCode::Char('в')
                | KeyCode::Char('т') => {
                    self.respond_to_confirmation(false);
                }
                // A canary stage window (#705): ↑/↓ pick a host, Space
                // leaves it out or brings it back.
                KeyCode::Up | KeyCode::Down
                    if self
                        .pending_confirm
                        .as_ref()
                        .is_some_and(|p| p.stage.as_ref().is_some_and(|s| s.excluded.len() > 1)) =>
                {
                    if let Some(stage) = self.pending_confirm.as_mut().and_then(|p| p.stage.as_mut()) {
                        stage.move_by(if key.code == KeyCode::Up { -1 } else { 1 });
                    }
                }
                KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('ч')
                    if self
                        .pending_confirm
                        .as_ref()
                        .is_some_and(|p| p.stage.as_ref().is_some_and(|s| s.excluded.len() > 1)) =>
                {
                    if let Some(stage) = self.pending_confirm.as_mut().and_then(|p| p.stage.as_mut()) {
                        stage.toggle();
                    }
                }
                // Expand / collapse the fleet radius (#435).
                KeyCode::Char('l') | KeyCode::Char('д') => {
                    if let Some(p) = self
                        .pending_confirm
                        .as_mut()
                        .filter(|p| !p.radius.is_empty())
                    {
                        p.radius_expanded = !p.radius_expanded;
                    }
                }
                // A dialog taller than the screen scrolls (#658); otherwise
                // PgUp/PgDn/End move the chat behind it, as before.
                KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
                    if self.pending_confirm.as_ref().is_some_and(|p| p.scrolls()) =>
                {
                    if let Some(p) = self.pending_confirm.as_mut() {
                        let page = p.scroll_page.max(1) as isize;
                        match key.code {
                            KeyCode::Up => p.scroll_by(-1),
                            KeyCode::Down => p.scroll_by(1),
                            KeyCode::PageUp => p.scroll_by(-page),
                            KeyCode::PageDown => p.scroll_by(page),
                            KeyCode::Home => p.scroll = 0,
                            _ => p.scroll = p.scroll_max,
                        }
                    }
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_add(5);
                    self.clamp_scroll();
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_sub(5);
                }
                KeyCode::End => {
                    self.scroll = 0;
                }
                _ => {}
            },
            AppMode::Interactive => {
                // Ctrl+T toggles the terminal view: hides the terminal while
                // keeping the PTY alive in the background. To fully close the
                // terminal, close the tab (Ctrl+W) or exit the session.
                if ctrl_key('t', 'е') {
                    self.hide_interactive_view();
                    return;
                }
                // Ctrl+N — new tab (local). Intercepted always: the new tab
                // starts in agent mode, the current terminal stays alive in
                // the background. No toggle_interactive — old PTY untouched.
                if ctrl_key('n', 'т') {
                    self.new_tab();
                    return;
                }
                // Ctrl+W — close the active tab. Last tab quits. Intercepted
                // always: the terminal is torn down inside close_tab.
                if ctrl_key('w', 'ц') {
                    self.close_tab();
                    return;
                }
                // Ctrl+V — paste the clipboard into the PTY (#494). The key
                // used to go through as a raw 0x16, which shells show as `^V`
                // and Windows terminals never turn into a paste. An empty or
                // unreadable clipboard still sends 0x16 (vim, quoted-insert).
                // Ctrl+Shift+V too, for terminals that pass it through.
                if ctrl_key('v', 'м') || ctrl_key('V', 'М') {
                    let text = arboard::Clipboard::new()
                        .and_then(|mut c| c.get_text())
                        .unwrap_or_default();
                    if !text.is_empty() {
                        self.paste_to_terminal(&text);
                        return;
                    }
                }
                // Tab navigation when multiple tabs are open: switch the active
                // tab while preserving per-tab terminal state. PTY stays alive
                // in the background — no teardown, no toggle_interactive.
                if self.tab_indices().len() > 1 {
                    let switch = match (key.code, key.modifiers) {
                        (KeyCode::Tab, m) if m.contains(KeyModifiers::CONTROL) => {
                            if m.contains(KeyModifiers::SHIFT) {
                                self.prev_tab();
                            } else {
                                self.next_tab();
                            }
                            true
                        }
                        (KeyCode::BackTab, _) => {
                            self.prev_tab();
                            true
                        }
                        (KeyCode::PageDown, m) if m.contains(KeyModifiers::CONTROL) => {
                            self.next_tab();
                            true
                        }
                        (KeyCode::PageUp, m) if m.contains(KeyModifiers::CONTROL) => {
                            self.prev_tab();
                            true
                        }
                        _ => false,
                    };
                    if switch {
                        return;
                    }
                }
                // PgUp/PgDn — scroll through terminal history (scrollback)
                // when in primary screen. In alt-screen (vim/htop/less)
                // these keys are forwarded to the PTY so the remote
                // application receives them — matching mouse wheel logic.
                // Ctrl+PageUp/Ctrl+PageDown are NOT intercepted here: with
                // a single session they pass to the PTY, with multiple
                // sessions the tab-switch gate above consumes them.
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && (key.code == KeyCode::PageUp || key.code == KeyCode::PageDown)
                {
                    if let Some(t) = self.terminal.as_mut() {
                        if !t.is_alt_screen() {
                            let rows = t.rows() as i32;
                            if key.code == KeyCode::PageUp {
                                t.scroll_display(rows.max(1));
                            } else {
                                t.scroll_display(-rows.max(1));
                            }
                            return;
                        }
                    }
                }
                // Convert the key event to terminal input bytes.
                let bytes = key_to_bytes(key);
                if !bytes.is_empty() {
                    // Reset scrollback to bottom on keyboard input.
                    if let Some(t) = self.terminal.as_mut() {
                        t.scroll_to_bottom();
                    }
                    // Append to pending input (multiple keys may arrive per loop iteration).
                    match &mut self.pending_term_input {
                        Some(existing) => existing.extend_from_slice(&bytes),
                        None => self.pending_term_input = Some(bytes),
                    }
                }
            }
            AppMode::PasswordInput => match key.code {
                KeyCode::Enter => {
                    let password = self.input.clone();
                    if !password.is_empty() {
                        // Only a request made in this session: a password
                        // for one host must never reach another (#731 review).
                        let for_ctrl_o = self.own_password_target();
                        if for_ctrl_o || self.own_pending_ssh().is_some() {
                            self.pending_ssh_password = Some(password);
                            self.input.clear();
                            self.cursor_pos = 0;
                            if for_ctrl_o {
                                // Ctrl+O password entry — trigger delayed connect.
                                self.ctrl_o_needs_connect = true;
                                self.mode = AppMode::Normal;
                            } else {
                                self.mode = AppMode::Thinking;
                                self.agent_running = true;
                            }
                        } else {
                            // Regular secret variable — never sent to the LLM.
                            self.secret_counter += 1;
                            let var_name = format!("$FILAR_SECRET_{}", self.secret_counter);
                            self.secrets.insert(var_name.clone(), password);
                            let agent_msg = format!(
                                "Password provided as secret variable {}. \
                                 Use this variable directly in your commands.",
                                var_name
                            );
                            self.push_message(ChatBlock::System(format!(
                                "Password provided as {} (hidden)",
                                var_name
                            )));
                            self.scroll = 0;
                            self.input.clear();
                            self.cursor_pos = 0;
                            self.begin_agent_request(agent_msg);
                        }
                    }
                }
                KeyCode::Esc => {
                    self.input.clear();
                    self.cursor_pos = 0;
                    let was_ctrl_o = self.own_password_target();
                    if was_ctrl_o {
                        if let Some(sid) = self.ctrl_o_pending_session_id.take() {
                            self.connect_settled(sid, false);
                        }
                        self.ctrl_o_pending_target = None;
                    }
                    self.mode = AppMode::Normal;
                    if was_ctrl_o {
                        // Cancelling password entry aborts the pending Ctrl+O
                        // connect: its floor stops being folded and only the
                        // active transport's tags hold (#414 review).
                        self.settle_pending_swap();
                    }
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.insert_char(c);
                }
                KeyCode::Backspace => {
                    self.backspace_at_cursor();
                }
                KeyCode::Delete => {
                    self.delete_at_cursor();
                }
                KeyCode::Left => {
                    self.cursor_pos = self.cursor_pos.saturating_sub(1);
                }
                KeyCode::Right => {
                    let char_count = self.input.chars().count();
                    self.cursor_pos = (self.cursor_pos + 1).min(char_count);
                }
                KeyCode::Home => {
                    self.cursor_pos = 0;
                }
                KeyCode::End => {
                    self.cursor_pos = self.input.chars().count();
                }
                _ => {}
            },
        }
    }

    /// Clamp `scroll` so the user cannot scroll past the content.
    ///
    /// Uses the last-known chat area height and cached line count.  Called
    /// after mouse-wheel and PageUp adjustments, and also during render for
    /// a definitive clamp.
    fn clamp_scroll(&mut self) {
        if self.chat_area.height == 0 {
            return;
        }
        // Borderless layout: full height is the visible height.
        let visible_height = self.chat_area.height as usize;
        let max_scroll = self.layout_cache.lines.len().saturating_sub(visible_height);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
    }

    /// Handle a mouse event (scroll wheel, clicks, drags).
    ///
    /// Help-bar clicks work in all modes; other mouse events are active in
    /// all modes except `Interactive` and `PasswordInput`.
    pub fn handle_mouse(&mut self, m: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};

        // Over the other pane of a split (#730): that pane's zones.
        if self.route_mouse_to_pane(&m) {
            return;
        }

        // The file viewer (#823) covers its pane: it takes the mouse there
        // unless another window is over it.
        if !self.help_overlay_visible && !self.host_select_visible {
            if let Some((_, editor)) = self.file_panels.as_mut().and_then(|fp| fp.editor.as_mut()) {
                match m.kind {
                    MouseEventKind::ScrollUp => editor.wheel(true),
                    MouseEventKind::ScrollDown => editor.wheel(false),
                    _ => {}
                }
                return;
            }
            if let Some(viewer) = self.file_panels.as_mut().and_then(|fp| fp.viewer.as_mut()) {
                match m.kind {
                    MouseEventKind::ScrollUp => viewer.wheel(true),
                    MouseEventKind::ScrollDown => viewer.wheel(false),
                    _ => {}
                }
                return;
            }
        }

        // When the help overlay is visible, consume all mouse events.
        if self.help_overlay_visible {
            return;
        }

        // When the host-selection overlay is visible, consume all mouse events.
        if self.host_select_visible {
            return;
        }

        // When the session-selection overlay is visible, consume all mouse events.
        if self.session_select_visible {
            return;
        }

        // Help-bar clicks work in ALL modes (including Interactive/Password).
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            if let HitZone::HelpBar = self.hit_test(m.column, m.row) {
                for (rect, action) in &self.helpbar_zones {
                    if m.column >= rect.x
                        && m.column < rect.x + rect.width
                        && m.row >= rect.y
                        && m.row < rect.y + rect.height
                    {
                        self.execute_help_action(*action);
                        return;
                    }
                }
                return;
            }
        }

        // Mouse events in Interactive mode are handled separately.
        if self.mode == AppMode::Interactive {
            self.handle_interactive_mouse(m);
            return;
        }

        // No mouse events in PasswordInput mode.
        if self.mode == AppMode::PasswordInput {
            return;
        }

        let zone = self.hit_test(m.column, m.row);

        match m.kind {
            // --- Scroll wheel ---
            MouseEventKind::ScrollUp => {
                if matches!(
                    zone,
                    HitZone::Chat { .. } | HitZone::ChatEmpty | HitZone::ScrollIndicator
                ) {
                    self.scroll = self.scroll.saturating_add(3);
                    self.clamp_scroll();
                }
            }
            MouseEventKind::ScrollDown => {
                if matches!(
                    zone,
                    HitZone::Chat { .. } | HitZone::ChatEmpty | HitZone::ScrollIndicator
                ) {
                    self.scroll = self.scroll.saturating_sub(3);
                }
            }
            // --- Left click ---
            MouseEventKind::Down(MouseButton::Left) => match zone {
                HitZone::Scrollbar => {
                    self.mouse_drag = Some(DragKind::Scrollbar);
                    self.update_scrollbar_drag(m.row);
                }
                HitZone::ScrollIndicator => {
                    self.scroll = 0;
                }
                HitZone::Input if self.mode == AppMode::Normal => {
                    self.set_cursor_from_click(m.column, m.row);
                }
                HitZone::ConfirmButton(approve) => {
                    self.respond_to_confirmation(approve);
                }
                HitZone::Chat { line_idx } => {
                    // Click on OutputToggle or Command header → toggle collapse.
                    // For non-collapsing headers (User, Agent, etc.), fall through
                    // to the text-selection path so users can select header text.
                    if let Some(rl) = self.layout_cache.lines.get(line_idx) {
                        match rl.region {
                            crate::ui::layout_cache::LineRegion::OutputToggle => {
                                if let Some(block_idx) = rl.block_index {
                                    self.toggle_collapse(block_idx);
                                }
                                return;
                            }
                            crate::ui::layout_cache::LineRegion::Header => {
                                if let Some(block_idx) = rl.block_index {
                                    // Only toggle for Command blocks with output.
                                    if matches!(
                                        self.messages.get(block_idx),
                                        Some(ChatBlock::Command {
                                            output: Some(_),
                                            ..
                                        })
                                    ) {
                                        self.toggle_collapse(block_idx);
                                        return;
                                    }
                                }
                                // Non-collapsing header — fall through to selection.
                            }
                            _ => {}
                        }
                    }
                    // --- Text selection ---
                    let cell_col = (m.column.saturating_sub(self.chat_area.x)) as usize;
                    let char_col = crate::ui::cell_to_char_col(
                        &self.displayed_line_text(line_idx),
                        cell_col,
                    );
                    // Detect double/triple click (< 400 ms, same position).
                    let now = Instant::now();
                    let is_repeat = self
                        .last_click_time
                        .is_some_and(|t| now.duration_since(t) < Duration::from_millis(400))
                        && self.last_click_pos == Some((line_idx, char_col));
                    if is_repeat {
                        self.click_count = (self.click_count % 3) + 1;
                    } else {
                        self.click_count = 1;
                    }
                    self.last_click_time = Some(now);
                    self.last_click_pos = Some((line_idx, char_col));

                    match self.click_count {
                        2 => {
                            // Double click — select word.
                            self.select_word(line_idx, char_col);
                            self.mouse_drag = Some(DragKind::Selection);
                        }
                        3 => {
                            // Triple click — select line.
                            self.select_line(line_idx);
                            self.mouse_drag = Some(DragKind::Selection);
                        }
                        _ => {
                            // Single click — start char selection.
                            self.selection = Some(Selection {
                                anchor_line: line_idx,
                                anchor_col: char_col,
                                head_line: line_idx,
                                head_col: char_col,
                            });
                            self.mouse_drag = Some(DragKind::Selection);
                        }
                    }
                }
                _ => {}
            },
            // --- Drag ---
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.mouse_drag == Some(DragKind::Scrollbar) {
                    self.update_scrollbar_drag(m.row);
                } else if self.mouse_drag == Some(DragKind::Selection) {
                    // Update selection head to current mouse position.
                    if let Some((line_idx, char_col)) = self.screen_to_line_col(m.column, m.row) {
                        if let Some(sel) = &mut self.selection {
                            sel.head_line = line_idx;
                            sel.head_col = char_col;
                        }
                    }
                    // Auto-scroll when dragging near the top or bottom edge.
                    if self.chat_area.height > 0 {
                        let edge = m.row;
                        let top = self.chat_area.y;
                        let bottom = self.chat_area.y + self.chat_area.height - 1;
                        if edge <= top {
                            self.scroll = self.scroll.saturating_add(1);
                            self.clamp_scroll();
                        } else if edge >= bottom {
                            self.scroll = self.scroll.saturating_sub(1);
                        }
                    }
                }
            }
            // --- Mouse up ---
            MouseEventKind::Up(MouseButton::Left) => {
                if self.mouse_drag == Some(DragKind::Selection) {
                    // If selection is empty (click without drag), clear it.
                    if self.selection.as_ref().is_some_and(|s| s.is_empty()) {
                        self.selection = None;
                    } else {
                        // Copy on select (non-empty selection).
                        self.copy_selection_to_clipboard();
                    }
                }
                self.mouse_drag = None;
            }
            // --- Hover (track which button is under cursor) ---
            // NOTE: hover only updates visual highlighting — it must NOT
            // change confirm_selected, so the Enter safety-default (Deny)
            // is preserved until the user explicitly toggles via keyboard.
            MouseEventKind::Moved => {
                if let HitZone::ConfirmButton(approve) = zone {
                    self.hovered_button = Some(approve);
                } else {
                    self.hovered_button = None;
                }
            }
            _ => {}
        }
    }

    /// Handle a mouse event in Interactive terminal mode.
    ///
    /// If the terminal application has requested mouse events (SGR/legacy mode),
    /// all mouse events are encoded and forwarded to the PTY. Otherwise filar
    /// owns the mouse: scroll wheel (scrollback or arrow keys on the alt
    /// screen) and drag-select copy, without sending bytes to the remote.
    fn handle_interactive_mouse(&mut self, m: crossterm::event::MouseEvent) {
        use crossterm::event::MouseEventKind;

        let area = self.terminal_area;
        if area.width == 0 || area.height == 0 {
            return;
        }

        // Detect scrollbar column: rightmost column of the terminal area.
        // Mouse events on the scrollbar are intercepted before forwarding to PTY.
        let scrollbar_col = area.x + area.width - 1;
        let on_scrollbar =
            m.column == scrollbar_col && m.row >= area.y && m.row < area.y + area.height;

        let dragging_scrollbar = self.mouse_drag == Some(DragKind::Scrollbar);
        if on_scrollbar || dragging_scrollbar {
            match m.kind {
                MouseEventKind::Down(_) if on_scrollbar => {
                    self.mouse_drag = Some(DragKind::Scrollbar);
                    self.terminal_scrollbar_drag(m.row);
                    return;
                }
                MouseEventKind::Drag(_) if dragging_scrollbar => {
                    self.terminal_scrollbar_drag(m.row);
                    return;
                }
                MouseEventKind::Up(_) if dragging_scrollbar => {
                    self.mouse_drag = None;
                    return;
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    // Wheel on scrollbar: handle as scroll (fall through to
                    // the scroll-wheel branch below, which already works).
                }
                _ => return,
            }
        }

        // --- rest of existing handler (outside terminal area, mouse mode, wheel) ---

        // Ignore events outside the terminal area (scrollbar already handled above).
        if m.column < area.x
            || m.column >= area.x + area.width
            || m.row < area.y
            || m.row >= area.y + area.height
        {
            return;
        }

        // 1-based coordinates relative to the terminal area (SGR convention).
        let x = (m.column - area.x + 1) as usize;
        let y = (m.row - area.y + 1) as usize;

        let mouse_mode = self.terminal.as_ref().is_some_and(|t| t.mouse_mode());
        let sgr_mouse = self.terminal.as_ref().is_some_and(|t| t.sgr_mouse());
        let alt_screen = self.terminal.as_ref().is_some_and(|t| t.is_alt_screen());

        if mouse_mode {
            // Forward mouse events to the terminal (vim/less/etc. requested them).
            // Filar drag-select is disabled in this path so PTY apps keep the mouse.
            self.selection = None;
            self.mouse_drag = None;
            if sgr_mouse {
                // SGR encoding: \x1b[<{button};{x};{y}M/m
                if let Some(seq) = encode_sgr_mouse(&m, x, y) {
                    self.push_term_input(&seq);
                }
            } else {
                // Legacy encoding: \x1b[M followed by 3 bytes (button+32, x+32, y+32).
                // Coordinates are clamped to 255 (max for legacy format).
                if let Some(seq) = encode_legacy_mouse(&m, x, y) {
                    self.push_term_input(&seq);
                }
            }
            return;
        }

        // No mouse mode — filar owns the mouse: scroll wheel + drag-select copy.
        use crossterm::event::MouseButton;
        let vis_col = m.column.saturating_sub(area.x) as usize;
        let vis_row = m.row.saturating_sub(area.y) as usize;
        match m.kind {
            MouseEventKind::ScrollUp => {
                if alt_screen {
                    // Translate wheel to arrow keys (3 per tick).
                    let arrows = b"\x1b[A\x1b[A\x1b[A";
                    self.push_term_input(arrows);
                } else if let Some(t) = self.terminal.as_mut() {
                    t.scroll_display(3);
                }
            }
            MouseEventKind::ScrollDown => {
                if alt_screen {
                    let arrows = b"\x1b[B\x1b[B\x1b[B";
                    self.push_term_input(arrows);
                } else if let Some(t) = self.terminal.as_mut() {
                    t.scroll_display(-3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = Some(Selection {
                    anchor_line: vis_row,
                    anchor_col: vis_col,
                    head_line: vis_row,
                    head_col: vis_col,
                });
                self.mouse_drag = Some(DragKind::Selection);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.mouse_drag == Some(DragKind::Selection) {
                    if let Some(sel) = &mut self.selection {
                        sel.head_line = vis_row;
                        sel.head_col = vis_col;
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.mouse_drag == Some(DragKind::Selection) {
                    if self.selection.as_ref().is_some_and(|s| s.is_empty()) {
                        self.selection = None;
                    } else {
                        self.copy_selection_to_clipboard();
                    }
                }
                self.mouse_drag = None;
            }
            _ => {}
        }
    }

    /// Append bytes to the pending terminal input buffer.
    /// Paste `text` into the interactive terminal (#494): as bracketed paste
    /// when the application there enabled it, see
    /// [`crate::terminal::paste_bytes`]. Snaps the view to the bottom like
    /// typed keys.
    pub fn paste_to_terminal(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bracketed = match self.terminal.as_mut() {
            Some(t) => {
                t.scroll_to_bottom();
                t.bracketed_paste()
            }
            None => false,
        };
        let bytes = crate::terminal::paste_bytes(text, bracketed);
        self.push_term_input(&bytes);
    }

    pub(crate) fn push_term_input(&mut self, bytes: &[u8]) {
        match &mut self.pending_term_input {
            Some(existing) => existing.extend_from_slice(bytes),
            None => self.pending_term_input = Some(bytes.to_vec()),
        }
    }

    /// Execute the action associated with a help-bar click.
    fn execute_help_action(&mut self, action: HelpAction) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        match action {
            HelpAction::Send => {
                self.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
            }
            HelpAction::Shell => {
                // Insert `!` prefix if input is empty.
                if self.mode == AppMode::Normal && self.input.is_empty() {
                    self.insert_char('!');
                }
            }
            HelpAction::Terminal => {
                if self.in_cluster_tab() {
                    self.refuse_kube_shell();
                } else if self.in_winrm_tab() {
                    self.refuse_winrm_action(winrm_tab::WINRM_TERMINAL_REFUSAL);
                } else if self.in_net_tab() {
                    self.refuse_net_action(net_tab::NET_TERMINAL_REFUSAL);
                } else if self.in_db_tab() {
                    self.refuse_db_action(db_tab::DB_TERMINAL_REFUSAL);
                } else if self.in_fleet() {
                    self.fleet_refusal(FleetRefusal::Terminal);
                } else if self.connecting.is_some() {
                    self.push_message(ChatBlock::System(
                        "Still connecting: the terminal opens once the host is switched.".into(),
                    ));
                } else if !self.refuse_detached_terminal() {
                    self.toggle_interactive = true;
                }
            }
            HelpAction::Password if self.in_fleet() => {
                self.fleet_refusal(FleetRefusal::Password);
            }
            HelpAction::Password => {
                if self.mode == AppMode::Normal {
                    self.input.clear();
                    self.cursor_pos = 0;
                    self.mode = AppMode::PasswordInput;
                    if let Some((user, host, port)) = self.own_pending_ssh() {
                        self.push_message(ChatBlock::System(format!(
                            "Enter SSH password for {user}@{host}:{port}"
                        )));
                        self.scroll = 0;
                    }
                }
            }
            HelpAction::Quit => {
                if self.mode == AppMode::Interactive {
                    // Hide terminal view without killing PTY (persistent tabs).
                    self.hide_interactive_view();
                } else {
                    self.quit();
                }
            }
            HelpAction::CancelWork => {
                self.cancel_work();
            }
            HelpAction::Switch => {
                if self.mode == AppMode::Confirming {
                    self.confirm_selected = !self.confirm_selected;
                }
            }
            HelpAction::Confirm => {
                if self.mode == AppMode::Confirming {
                    self.respond_to_confirmation(self.confirm_selected);
                }
            }
            HelpAction::Approve => {
                if self.mode == AppMode::Confirming {
                    self.respond_to_confirmation(true);
                }
            }
            HelpAction::Deny => {
                if self.mode == AppMode::Confirming {
                    self.respond_to_confirmation(false);
                }
            }
            HelpAction::SendPassword => {
                if self.mode == AppMode::PasswordInput {
                    self.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
                }
            }
            HelpAction::Cancel => {
                if self.mode == AppMode::PasswordInput {
                    self.input.clear();
                    self.cursor_pos = 0;
                    self.mode = AppMode::Normal;
                }
            }
        }
    }

    /// Determine which UI zone a screen coordinate falls into.
    ///
    /// Uses the last-known areas (filled during render).  The caller is
    /// responsible for acting on the result.
    fn hit_test(&self, col: u16, row: u16) -> HitZone {
        // --- Confirm buttons (check first — modal overlays everything) ---
        for (rect, approved) in &self.confirm_button_areas {
            if col >= rect.x
                && col < rect.x + rect.width
                && row >= rect.y
                && row < rect.y + rect.height
            {
                return HitZone::ConfirmButton(*approved);
            }
        }

        // --- ↓ N new indicator (overlays the chat area) ---
        if self.indicator_area.width > 0
            && col >= self.indicator_area.x
            && col < self.indicator_area.x + self.indicator_area.width
            && row >= self.indicator_area.y
            && row < self.indicator_area.y + self.indicator_area.height
        {
            return HitZone::ScrollIndicator;
        }

        // --- Scrollbar (rightmost column of chat area, borderless) ---
        let visible_height = self.chat_area.height as usize;
        let total_lines = self.layout_cache.lines.len();
        let scrollbar_visible = total_lines > visible_height;
        if scrollbar_visible
            && self.chat_area.width > 0
            && col == self.chat_area.x + self.chat_area.width - 1
            && row >= self.chat_area.y
            && row < self.chat_area.y + self.chat_area.height
        {
            return HitZone::Scrollbar;
        }

        // --- Chat content (borderless, excluding scrollbar column) ---
        if self.chat_area.width > 1
            && self.chat_area.height > 0
            && col >= self.chat_area.x
            && col < self.chat_area.x + self.chat_area.width - 1
            && row >= self.chat_area.y
            && row < self.chat_area.y + self.chat_area.height
        {
            let inner_row = (row - self.chat_area.y) as usize;
            let skip = if total_lines > visible_height {
                total_lines.saturating_sub(visible_height + self.scroll)
            } else {
                0
            };
            let line_idx = skip + inner_row;
            if line_idx < total_lines {
                return HitZone::Chat { line_idx };
            } else {
                return HitZone::ChatEmpty;
            }
        }

        // --- Input field ---
        if self.input_area.width > 0
            && col >= self.input_area.x
            && col < self.input_area.x + self.input_area.width
            && row >= self.input_area.y
            && row < self.input_area.y + self.input_area.height
        {
            return HitZone::Input;
        }

        // --- Status bar ---
        if self.status_bar_area.width > 0
            && col >= self.status_bar_area.x
            && col < self.status_bar_area.x + self.status_bar_area.width
            && row >= self.status_bar_area.y
            && row < self.status_bar_area.y + self.status_bar_area.height
        {
            return HitZone::StatusBar;
        }

        // --- Help bar ---
        if self.help_bar_area.width > 0
            && col >= self.help_bar_area.x
            && col < self.help_bar_area.x + self.help_bar_area.width
            && row >= self.help_bar_area.y
            && row < self.help_bar_area.y + self.help_bar_area.height
        {
            return HitZone::HelpBar;
        }

        // --- Confirm buttons (checked at top of hit_test — see above) ---

        HitZone::Outside
    }

    /// Update scroll position from a scrollbar drag at the given row.
    ///
    /// Maps the row proportionally: top of track → scroll = max (top of
    /// content), bottom → scroll = 0 (bottom/latest).
    fn update_scrollbar_drag(&mut self, row: u16) {
        if self.chat_area.height == 0 {
            return;
        }
        // Borderless layout: full height is the visible height.
        let visible_height = self.chat_area.height as usize;
        let total_lines = self.layout_cache.lines.len();
        let max_scroll = total_lines.saturating_sub(visible_height);
        if max_scroll == 0 || visible_height == 0 {
            return;
        }
        let track_top = self.chat_area.y; // borderless — no top border
        let relative_row = (row.saturating_sub(track_top)) as usize;
        // Track spans rows 0..=visible_height-1.  Divide by (visible_height - 1)
        // so the bottom row maps to skip=max_scroll → scroll=0.
        let track_span = (visible_height - 1).max(1);
        let skip = relative_row * max_scroll / track_span;
        self.scroll = max_scroll.saturating_sub(skip).min(max_scroll);
    }

    /// Map a mouse row on the interactive terminal scrollbar to a
    /// display_offset delta and apply it. The scrollbar is rendered with
    /// position = scroll_len - offset (bottom-up), so the mapping inverts:
    /// relative_row → position → offset = scroll_len - position → delta.
    fn terminal_scrollbar_drag(&mut self, row: u16) {
        let area = self.terminal_area;
        if area.height < 2 {
            return;
        }
        let Some(ref mut t) = self.terminal else {
            return;
        };
        let visible_height = (area.height as usize).min(t.rows() as usize);
        if visible_height < 2 {
            return;
        }
        let total_lines = t.total_grid_lines();
        let scroll_len = total_lines.saturating_sub(visible_height);
        if scroll_len == 0 {
            return;
        }
        let track_top = area.y;
        let track_span = visible_height - 1;
        let relative_row = (row.saturating_sub(track_top) as usize).min(track_span);
        let position = relative_row * scroll_len / track_span;
        let desired_offset = (scroll_len - position) as i32;
        let current = t.display_offset() as i32;
        let delta = desired_offset - current;
        t.scroll_display(delta);
    }

    /// Set cursor position from a click in the input area.
    ///
    /// Reverses the `place_cursor` math: `cursor_pos = (row + scroll_offset) * inner_width + col`.
    /// Uses borderless geometry (prompt occupies columns 0..1, no top border).
    fn set_cursor_from_click(&mut self, col: u16, row: u16) {
        if self.input_area.width == 0 {
            return;
        }
        let prompt_width: u16 = 2; // prompt char + space
        let inner_x = self.input_area.x + prompt_width;
        let inner_y = self.input_area.y; // borderless — no top border
        let inner_width = (self.input_area.width.saturating_sub(prompt_width)).max(1) as usize;

        let relative_col = (col.saturating_sub(inner_x)) as usize;
        let relative_row = (row.saturating_sub(inner_y)) as usize;

        let char_count = self.input.chars().count();
        let pos = (relative_row + self.input_scroll_offset) * inner_width + relative_col;
        self.cursor_pos = pos.min(char_count);
    }

    /// Convert a screen `(col, row)` to `(line_idx, char_col)` in layout-cache
    /// space.  Returns `None` if the coordinate is outside the chat content.
    ///
    /// `line_idx` is the absolute index into `layout_cache.lines`.
    /// `char_col` is the character offset within that line (0-based).
    fn screen_to_line_col(&self, col: u16, row: u16) -> Option<(usize, usize)> {
        if self.chat_area.width <= 1 || self.chat_area.height == 0 {
            return None;
        }
        // Exclude scrollbar column (rightmost).
        if col >= self.chat_area.x + self.chat_area.width - 1 {
            return None;
        }
        if col < self.chat_area.x
            || row < self.chat_area.y
            || row >= self.chat_area.y + self.chat_area.height
        {
            return None;
        }
        let visible_height = self.chat_area.height as usize;
        let total_lines = self.layout_cache.lines.len();
        let skip = if total_lines > visible_height {
            total_lines.saturating_sub(visible_height + self.scroll)
        } else {
            0
        };
        let inner_row = (row - self.chat_area.y) as usize;
        let line_idx = skip + inner_row;
        if line_idx >= total_lines {
            return None;
        }
        let cell_col = (col - self.chat_area.x) as usize;
        let char_col =
            crate::ui::cell_to_char_col(&self.displayed_line_text(line_idx), cell_col);
        Some((line_idx, char_col))
    }

    /// Extract the plain-text content of a rendered line.
    ///
    /// Concatenates all span contents — stripping style information — to
    /// produce the raw text needed for clipboard copy.
    fn line_text(&self, line_idx: usize) -> String {
        self.layout_cache
            .lines
            .get(line_idx)
            .map(|rl| {
                rl.line
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .unwrap_or_default()
    }

    /// Text as displayed for selection, with the same legacy output copy as
    /// the renderer. The cached source remains untouched (#758).
    fn displayed_line_text(&self, line_idx: usize) -> String {
        let Some(rendered) = self.layout_cache.lines.get(line_idx) else {
            return String::new();
        };
        let legacy = self.theme.glyphs().is_ascii()
            && rendered.region == crate::ui::layout_cache::LineRegion::Output;
        let line = if legacy {
            crate::ui::replace_emoji_line(rendered.line.clone())
        } else {
            rendered.line.clone()
        };
        line.spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>()
    }

    /// Extract the selected text from the chat layout or the interactive grid.
    ///
    /// For the start and end lines, only the portion within the selection
    /// column range is included.  Middle lines are included in full.
    fn selected_text(&self) -> Option<String> {
        if self.mode == AppMode::Interactive {
            return self.term_selected_text();
        }
        self.selected_chat_text(self.theme.glyphs().is_ascii())
    }

    /// Extract chat selection using source text, mapping displayed legacy
    /// output columns back to their original grapheme boundaries (#758).
    fn selected_chat_text(&self, legacy_output: bool) -> Option<String> {
        let sel = self.selection.as_ref()?;
        if sel.is_empty() {
            return None;
        }
        let ((start_line, start_col), (end_line, end_col)) = sel.normalised();
        let mut result = String::new();
        for line_idx in start_line..=end_line {
            let text = self.line_text(line_idx);
            let legacy = legacy_output
                && self
                    .layout_cache
                    .lines
                    .get(line_idx)
                    .is_some_and(|rendered| {
                        rendered.region == crate::ui::layout_cache::LineRegion::Output
                    });
            let source_col = |col| {
                if legacy {
                    crate::ui::legacy_source_col(&text, col)
                } else {
                    col
                }
            };
            if line_idx == start_line && line_idx == end_line {
                // Single-line selection
                let s = source_col(start_col).min(text.chars().count());
                let e = source_col(end_col).min(text.chars().count());
                result.push_str(
                    &text
                        .chars()
                        .skip(s)
                        .take(e.saturating_sub(s))
                        .collect::<String>(),
                );
            } else if line_idx == start_line {
                let s = source_col(start_col).min(text.chars().count());
                result.push_str(&text.chars().skip(s).collect::<String>());
            } else if line_idx == end_line {
                let e = source_col(end_col).min(text.chars().count());
                result.push_str(&text.chars().take(e).collect::<String>());
            } else {
                result.push_str(&text);
            }
            if line_idx < end_line {
                result.push('\n');
            }
        }
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Extract selected text from the interactive terminal grid.
    fn term_selected_text(&self) -> Option<String> {
        let sel = self.selection.as_ref()?;
        if sel.is_empty() {
            return None;
        }
        let term = self.terminal.as_ref()?;
        let ((start_line, start_col), (end_line, end_col)) = sel.normalised();
        let mut result = String::new();
        for row in start_line..=end_line {
            let (sc, ec) = if row == start_line && row == end_line {
                (start_col, end_col)
            } else if row == start_line {
                (start_col, usize::MAX)
            } else if row == end_line {
                (0, end_col)
            } else {
                (0, usize::MAX)
            };
            result.push_str(&term.visible_range_text(row, sc, ec));
            if row < end_line {
                result.push('\n');
            }
        }
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Copy the current selection to the system clipboard.
    /// On success, shows a "copied" toast for ~1.5 seconds.
    fn copy_selection_to_clipboard(&mut self) {
        if let Some(text) = self.selected_text() {
            match arboard::Clipboard::new() {
                Ok(mut cb) => {
                    if cb.set_text(&text).is_ok() {
                        self.toast = Some((
                            "copied".to_string(),
                            Instant::now() + Duration::from_millis(1500),
                        ));
                    }
                }
                Err(_) => {
                    // Clipboard not available — silently ignore.
                    // Selection still works visually.
                }
            }
        }
    }

    /// Select a word at the given line and column.
    ///
    /// A "word" is a maximal run of non-whitespace characters.
    fn select_word(&mut self, line_idx: usize, col: usize) {
        let text = self.displayed_line_text(line_idx);
        let char_count = text.chars().count();
        if char_count == 0 {
            self.selection = Some(Selection {
                anchor_line: line_idx,
                anchor_col: 0,
                head_line: line_idx,
                head_col: 0,
            });
            return;
        }
        let col = col.min(char_count);
        let chars: Vec<char> = text.chars().collect();
        // Find word boundaries.
        let is_word_char = |c: char| !c.is_whitespace();
        // If cursor is on whitespace, select the whitespace run.
        let target_is_word = is_word_char(chars[col.min(char_count - 1)]);
        let mut start = col;
        while start > 0 && is_word_char(chars[start - 1]) == target_is_word {
            start -= 1;
        }
        let mut end = col;
        while end < char_count && is_word_char(chars[end]) == target_is_word {
            end += 1;
        }
        self.selection = Some(Selection {
            anchor_line: line_idx,
            anchor_col: start,
            head_line: line_idx,
            head_col: end,
        });
    }

    /// Select an entire line.
    fn select_line(&mut self, line_idx: usize) {
        let char_count = self.displayed_line_text(line_idx).chars().count();
        self.selection = Some(Selection {
            anchor_line: line_idx,
            anchor_col: 0,
            head_line: line_idx,
            head_col: char_count,
        });
    }

    /// Whether the toast is still active (not expired).
    pub fn toast_text(&self) -> Option<&str> {
        self.toast.as_ref().and_then(|(text, expiry)| {
            if *expiry > Instant::now() {
                Some(text.as_str())
            } else {
                None
            }
        })
    }

    /// Whether a proposal of `tool` will get a safety rating (#551, #631):
    /// a scorer is configured, this is not a fleet run (SSH or Kubernetes),
    /// and the tool is one the agent rates — mirrors the agents. A cluster
    /// tab rates its typed requests and log queries (`KubeAgent`); a shell
    /// or pod tab rates commands, not log queries or job bookkeeping
    /// (`Agent`).
    fn expects_safety_rating(&self, tool: &filar_core::ToolInvocation) -> bool {
        if !self.risk_scorer_on || self.in_fleet() || self.in_kube_fleet() {
            return false;
        }
        let typed =
            filar_agent::kube_tools::is_kube_tool_name(&tool.name) || is_log_tool(&tool.name);
        if self.kube.as_ref().is_some_and(|kube| kube.pod.is_none()) {
            return typed;
        }
        !typed
            && tool.name != filar_agent::tools::TOOL_BACKGROUND_JOB_STATUS
            && tool.name != filar_agent::tools::TOOL_LIST_BACKGROUND_JOBS
    }

    /// Link the command block at `idx` to the pending proposal's rating, when
    /// it is that proposal's block.
    fn link_block_to_proposal(&mut self, idx: usize, command: &str) {
        let matches = self
            .pending_proposal
            .as_ref()
            .is_some_and(|(cmd, _, _)| cmd == command);
        if let (true, Some(pid)) = (matches, self.pending_proposal_id) {
            self.block_proposals.insert(idx, (pid, command.to_string()));
        }
    }

    /// The safety rating shown for the block at `idx`, if any (#551).
    pub fn block_safety(&self, idx: usize) -> Option<&SafetyScore> {
        let (pid, cmd) = self.block_proposals.get(&idx)?;
        match self.messages.get(idx) {
            Some(ChatBlock::Command { command, .. }) if command == cmd => {
                self.safety_scores.get(pid)
            }
            _ => None,
        }
    }

    /// Safety ratings of the active session's command blocks for an export
    /// of [`App::full_history`] (#663): folded blocks first, then the feed,
    /// each checked against its command like [`App::block_safety`], so a stale
    /// link writes nothing rather than a rating on someone else's command.
    pub fn export_safety(&self) -> ExportSafety {
        let s = self.active_session();
        let offset = s.folded_history.len();
        let rated =
            |blocks: &[ChatBlock], idx: usize, (pid, cmd): &(u64, String)| match blocks.get(idx) {
                Some(ChatBlock::Command { command, .. }) if command == cmd => {
                    s.safety_scores.get(pid).cloned()
                }
                _ => None,
            };
        let folded = s
            .folded_block_proposals
            .iter()
            .filter_map(|(idx, link)| Some((*idx, rated(&s.folded_history, *idx, link)?)));
        let feed = s
            .block_proposals
            .iter()
            .filter_map(|(idx, link)| Some((offset + idx, rated(&s.messages, *idx, link)?)));
        ExportSafety {
            by_block: folded.chain(feed).collect(),
            thresholds: self.risk_thresholds,
        }
    }

    /// Safety badges of the active session's command blocks, for the chat
    /// layout: message index → (label, level).
    pub fn safety_badges(&self) -> HashMap<usize, (String, SafetyLevel)> {
        self.block_proposals
            .keys()
            .filter_map(|idx| {
                self.block_safety(*idx)
                    .map(|s| (*idx, (s.label(), s.level(self.risk_thresholds))))
            })
            .collect()
    }

    /// The safety rating of the command in the confirmation dialog, if any.
    pub fn confirm_safety(&self) -> Option<&SafetyScore> {
        let pid = self.pending_confirm.as_ref()?.proposal_id?;
        self.safety_scores.get(&pid)
    }

    /// Respond to a pending confirmation request.
    fn respond_to_confirmation(&mut self, approved: bool) {
        // A stage window with every host left out (#705 review): approving
        // it runs nothing, so it is a denial — to the agent and the journal.
        let approved = approved
            && !self
                .pending_confirm
                .as_ref()
                .and_then(|p| p.stage.as_ref())
                .is_some_and(|s| s.included() == 0);
        if let Some(mut confirm) = self.pending_confirm.take() {
            confirm.reply(approved);
            let tool = self
                .pending_proposal
                .as_ref()
                .filter(|(cmd, _, _)| *cmd == confirm.command)
                .map(|(_, _, tool)| tool.clone());
            let command = confirm.command.clone();
            // The user's answer is an audit decision (#698) — including the
            // deny on Ctrl+Z/Ctrl+C and auto-deny on quit, which funnels through
            // here too. F2 is
            // a mode switch, not an answer, and journals separately.
            if let Some(audit) = &self.audit {
                audit.send(crate::audit::AuditInput::Decision {
                    session_id: self.sessions[self.active].id.0.to_string(),
                    command: command.clone(),
                    approved,
                    mode_switch: false,
                });
            }
            self.push_message(ChatBlock::Command {
                command: confirm.command,
                explanation: confirm.explanation,
                output: None,
                approved,
                tool,
            });
            if let Some(pid) = confirm.proposal_id {
                let idx = self.messages.len() - 1;
                self.block_proposals.insert(idx, (pid, command));
            }
            self.mode = AppMode::Thinking;
            // Clear modal hit-test state so stale button areas don't swallow clicks.
            self.confirm_button_areas.clear();
            self.hovered_button = None;
        }
        // Save transcript if in Explain mode (denied commands are part of the protocol).
        self.save_transcript_silent();
    }

    /// Compute the default collapse state for a chat block.
    /// A Command block is collapsed by default if its output has more than 6 lines.
    /// A Summary block is always collapsed by default: it is there to be
    /// auditable, not to push the conversation off the screen.
    ///
    /// In the fleet (#438) any command block with more than its headline is
    /// collapsed: the difference table lives in the side panel, and the feed
    /// keeps one line per operation rather than a sheet of text.
    fn default_collapsed_for(msg: &ChatBlock, fleet: bool) -> bool {
        match msg {
            ChatBlock::Command {
                output: Some(out), ..
            } if fleet => out.lines().count() > 1,
            ChatBlock::Command {
                output: Some(out), ..
            } => out.lines().count() > 6,
            ChatBlock::Summary { .. } => true,
            _ => false,
        }
    }

    /// Compute the set of collapsed block indices from `collapsed_overrides`
    /// and defaults.  `collapsed_overrides` can force either state.
    pub fn collapsed_set(&self) -> HashSet<usize> {
        let fleet = self.in_fleet();
        self.messages
            .iter()
            .enumerate()
            .filter_map(|(idx, msg)| {
                let is_collapsed = self
                    .collapsed_overrides
                    .get(&idx)
                    .copied()
                    .unwrap_or_else(|| Self::default_collapsed_for(msg, fleet));
                if is_collapsed {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Toggle the collapse state of a command block.
    /// Bumps `message_rev` so the layout cache rebuilds.
    fn toggle_collapse(&mut self, block_idx: usize) {
        let fleet = self.in_fleet();
        let is_collapsed = self
            .collapsed_overrides
            .get(&block_idx)
            .copied()
            .unwrap_or_else(|| {
                self.messages
                    .get(block_idx)
                    .is_some_and(|m| Self::default_collapsed_for(m, fleet))
            });
        self.collapsed_overrides.insert(block_idx, !is_collapsed);
        self.message_rev = self.message_rev.wrapping_add(1);
    }

    /// Return the current spinner character based on `tick`.
    ///
    /// Uses braille frames in modern terminals (Windows Terminal),
    /// ASCII fallback (`|/-\`) in conhost.
    pub fn spinner_char(&self) -> &'static str {
        static IS_WT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let is_wt = *IS_WT.get_or_init(|| std::env::var("WT_SESSION").is_ok());
        const BRAILLE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        const ASCII: &[&str] = &["|", "/", "-", "\\"];
        let frames = if is_wt { BRAILLE } else { ASCII };
        frames[(self.tick as usize) % frames.len()]
    }

    /// Handle a TUI event (forwarded agent event or TUI-specific event).
    pub fn handle_agent_event(&mut self, event: TuiEvent) {
        let is_confirm_request = matches!(
            &event,
            TuiEvent::ConfirmationRequest { .. } | TuiEvent::StageConfirmationRequest { .. }
        );
        let sid = event
            .session_id()
            .unwrap_or(self.sessions[self.active].id);

        // Dispatch to the originating session. Save the active index so we can
        // restore it after applying the event to a non-active tab.
        let orig_active = self.active;
        let is_background = self.sessions[orig_active].id != sid;

        if let Some(idx) = self.find_session_idx(sid) {
            self.active = idx;
        } else {
            // Session closed while event was in flight — discard.
            tracing::debug!(?sid, "discarding event for closed session");
            return;
        }

        let mut auto_scroll = true;
        match event {
            TuiEvent::Agent {
                session_id,
                event: agent_event,
            } => match agent_event {
                filar_agent::AgentEvent::Started => {
                    self.mode = AppMode::Thinking;
                    self.active_session_mut().background_activity = true;
                }
                filar_agent::AgentEvent::TextDelta(s) => {
                    if self.streaming {
                        if let Some(ChatBlock::Agent(ref mut text)) = self.messages.last_mut() {
                            text.push_str(&s);
                        } else {
                            self.push_message(ChatBlock::Agent(s));
                        }
                    } else {
                        self.push_message(ChatBlock::Agent(s));
                        self.streaming = true;
                    }
                    self.message_rev = self.message_rev.wrapping_add(1);
                    auto_scroll = self.scroll == 0;
                }
                filar_agent::AgentEvent::CommandProposed {
                    proposal_id,
                    command,
                    explanation,
                    tool,
                    ..
                } => {
                    if self.expects_safety_rating(&tool) {
                        self.safety_scores.insert(proposal_id, SafetyScore::Pending);
                    }
                    let explanation = self.with_fleet_radius(explanation);
                    self.pending_proposal = Some((command, explanation, tool));
                    self.pending_proposal_id = Some(proposal_id);
                }
                filar_agent::AgentEvent::CommandScored {
                    proposal_id,
                    safety_pct,
                    confidence,
                    model,
                    cost_usd,
                    unavailable,
                } => {
                    let score = match safety_pct {
                        Some(pct) if !unavailable => SafetyScore::Ready {
                            pct,
                            confidence,
                            model,
                        },
                        _ => SafetyScore::Unavailable { model },
                    };
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                        s.safety_scores.insert(proposal_id, score);
                        s.risk_ratings += 1;
                        if let Some(c) = cost_usd {
                            let total = s.risk_cost_usd.unwrap_or(0.0) + c;
                            s.risk_cost_usd = Some((total * 1_000_000.0).round() / 1_000_000.0);
                        }
                        // The badge is part of the cached chat layout.
                        s.message_rev = s.message_rev.wrapping_add(1);
                    }
                    auto_scroll = self.scroll == 0;
                }
                filar_agent::AgentEvent::CommandAudited {
                    verdict,
                    reason,
                    arbiter_model,
                    unavailable,
                } => {
                    self.pending_audit = Some(PendingAudit {
                        verdict,
                        reason,
                        arbiter_model,
                        unavailable,
                    });
                }
                filar_agent::AgentEvent::LogQueryFinished {
                    command,
                    source,
                    language,
                    start,
                    end,
                    lines,
                    truncated,
                    raw,
                    ..
                } => {
                    *self.log_queries.entry(source.clone()).or_insert(0) += 1;
                    // Bounded: details whose block never came are dropped
                    // oldest first.
                    if self.pending_log_details.len() >= 8 {
                        self.pending_log_details.remove(0);
                    }
                    self.pending_log_details.push(LogDetail {
                        command,
                        source,
                        language,
                        start,
                        end,
                        lines,
                        truncated,
                        raw,
                    });
                }
                filar_agent::AgentEvent::ClusterChanged { trace } => {
                    // The trace of a cluster write (#639): in the feed and
                    // the session export, like the debug-container trace.
                    self.push_message(ChatBlock::System(trace));
                }
                filar_agent::AgentEvent::FleetChanged { trace } => {
                    // A canary fleet write stage (#704): in the feed and the
                    // session export, like a cluster write.
                    self.push_message(ChatBlock::System(trace));
                }
                filar_agent::AgentEvent::SqlClassified { proposal_id, trace, .. } => {
                    // The SQL gate's verdict on a query (#722): in the feed
                    // and the session export, before the confirmation window,
                    // which repeats it next to the SQL (#724).
                    self.sql_gate_trace = Some((proposal_id, trace.clone()));
                    self.push_message(ChatBlock::System(trace));
                }
                filar_agent::AgentEvent::CommandFinished {
                    command,
                    output,
                    denied,
                    ..
                } => {
                    // A network tab learns its model and version from the
                    // vendor's version command once it has run through the
                    // usual confirmation (#717) — nothing is sent for it.
                    if !denied && self.in_net_tab() {
                        self.learn_net_device(sid, &command, &output);
                    }
                    if !denied {
                        self.streaming = false;
                        auto_scroll = self.scroll == 0;
                        let proposal = self
                            .pending_proposal
                            .as_ref()
                            .filter(|(cmd, _, _)| *cmd == command);
                        let explanation = proposal
                            .map(|(_, expl, _)| expl.clone())
                            .unwrap_or_default();
                        let tool = proposal.map(|(_, _, tool)| tool.clone());
                        let mut updated = false;
                        // The block awaiting this output is usually the last
                        // one; a cancelled fleet run (#437) delivers its
                        // partial result after the `Cancelled` note, so look
                        // back past system notes — never past the user's turn.
                        let pending = self
                            .messages
                            .iter()
                            .rposition(|b| !matches!(b, ChatBlock::System(_)))
                            .filter(|&i| matches!(&self.messages[i],
                                ChatBlock::Command { command: cmd, output: None, .. } if *cmd == command));
                        let mut block_idx = None;
                        if let Some(ChatBlock::Command {
                            output: ref mut o,
                            approved: ref mut a,
                            ..
                        }) = pending.and_then(|i| self.messages.get_mut(i))
                        {
                            *o = Some(output.clone());
                            *a = true;
                            updated = true;
                            block_idx = pending;
                            self.message_rev = self.message_rev.wrapping_add(1);
                        }
                        if updated {
                            // Approved through the dialog: the block was
                            // linked to its rating when it was pushed.
                        } else {
                            self.push_message(ChatBlock::Command {
                                command: command.clone(),
                                explanation,
                                output: Some(output.clone()),
                                approved: true,
                                tool,
                            });
                            let idx = self.messages.len() - 1;
                            self.link_block_to_proposal(idx, &command);
                            block_idx = Some(idx);
                        }
                        // A log query's summary and raw lines (#584).
                        if let Some(detail) = self
                            .pending_log_details
                            .iter()
                            .position(|detail| detail.command == command)
                            .map(|pos| self.pending_log_details.remove(pos))
                        {
                            if let Some(idx) = block_idx {
                                self.log_details.insert(idx, detail);
                                self.message_rev = self.message_rev.wrapping_add(1);
                            }
                        }
                    } else {
                        // A denial the user did not make carries its reason
                        // (the fleet gate refusing a write, #435; a timed-out
                        // confirmation) — say it, or it reads as the user's.
                        let line = if output.is_empty() {
                            format!("Denied: {command}")
                        } else {
                            format!("Denied: {command} — {output}")
                        };
                        self.push_message(ChatBlock::System(line));
                        auto_scroll = self.scroll == 0;
                    }
                    self.pending_proposal = None;
                    self.pending_proposal_id = None;
                    // Save transcript if in Explain mode.
                    self.save_transcript_silent();
                }
                filar_agent::AgentEvent::Finished(text) => {
                    let finished_text = text.clone();
                    if self.streaming {
                        if !text.is_empty() {
                            if let Some(ChatBlock::Agent(ref mut existing)) =
                                self.messages.last_mut()
                            {
                                *existing = text;
                                self.message_rev = self.message_rev.wrapping_add(1);
                            } else {
                                self.push_message(ChatBlock::Agent(text));
                            }
                        }
                        self.streaming = false;
                        auto_scroll = self.scroll == 0;
                    } else if !text.is_empty() {
                        self.push_message(ChatBlock::Agent(text));
                    }
                    self.mode = AppMode::Normal;
                    self.agent_running = false;
                    self.cancellation = None;
                    self.active_session_mut().background_activity = false;
                    // A replay step's turn ended (#669): its reply has the verdict.
                    let reply = match self.messages.last() {
                        Some(ChatBlock::Agent(t)) if !t.is_empty() => t.clone(),
                        _ => finished_text,
                    };
                    self.replay_turn_ended(Some(&reply));
                }
                filar_agent::AgentEvent::TokenUsage {
                    tokens_in,
                    tokens_out,
                    cost,
                    model,
                    arbiter,
                } => {
                    let threshold = self
                        .sessions
                        .iter()
                        .find(|s| s.id == session_id)
                        .and_then(|s| s.pending_llm_profile.as_deref())
                        .map(|p| self.compact_at_tokens_for(p));
                    if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                        if arbiter {
                            s.arbiter_tokens_in += tokens_in;
                            s.arbiter_tokens_out += tokens_out;
                            if let Some(c) = cost {
                                let total = s.arbiter_cost_usd.unwrap_or(0.0) + c;
                                s.arbiter_cost_usd = Some((total * 10000.0).round() / 10000.0);
                            }
                        } else {
                            s.tokens_in += tokens_in;
                            s.tokens_out += tokens_out;
                            // The size of the context that was actually sent,
                            // kept separately from the running total above:
                            // this is what compaction triggers on. Arbiter
                            // usage is excluded on purpose — the arbiter sends
                            // its own short prompt, not the session history.
                            // A zero means the provider reported usage without
                            // `prompt_tokens`, which tells us nothing.
                            if tokens_in > 0 {
                                s.last_prompt_tokens = Some(tokens_in);
                                // Measured below the threshold: the last
                                // compaction did help. Noted here, because the
                                // commands of the same turn may fill the
                                // context again before the next one, and that
                                // is worth a new compaction (#819).
                                if threshold
                                    .is_some_and(|t| !filar_core::should_compact(Some(tokens_in), t))
                                {
                                    s.compacted_without_relief = false;
                                    s.compaction_exhausted = false;
                                }
                            }
                            if let Some(c) = cost {
                                let total = s.cost_usd.unwrap_or(0.0) + c;
                                s.cost_usd = Some((total * 10000.0).round() / 10000.0);
                            }
                            let profile_key = s.pending_llm_profile.clone().unwrap_or_else(|| {
                                warn!("pending_llm_profile is None — usage attributed to default profile");
                                self.default_profile_name.clone()
                            });
                            let pu = s.per_profile.entry(profile_key.clone()).or_default();
                            pu.tokens_in += tokens_in;
                            pu.tokens_out += tokens_out;
                            if let Some(m) = model {
                                s.last_served_model = Some(m.clone());
                                s.model_per_profile.insert(profile_key, m);
                            }
                        }
                    }
                }
                filar_agent::AgentEvent::Error(err) => {
                    if self.streaming {
                        self.push_message(ChatBlock::System("response interrupted".into()));
                        self.streaming = false;
                        auto_scroll = self.scroll == 0;
                    }
                    self.push_message(ChatBlock::Error(err));
                    self.mode = AppMode::Normal;
                    self.agent_running = false;
                    self.cancellation = None;
                    self.active_session_mut().background_activity = false;
                    self.replay_turn_ended(None);
                }
                filar_agent::AgentEvent::LoopStopped(stop) => {
                    // The agent stopped on its own (#753): one line, then the
                    // model's summary streams in as a new answer block. A
                    // registered value (a chat password in the repeated
                    // command, #752) is masked like in exports.
                    let line = filar_core::redact_secrets(&stop.line(), self.secrets.as_ref());
                    self.push_message(ChatBlock::System(line));
                    auto_scroll = self.scroll == 0;
                }
                filar_agent::AgentEvent::Cancelled { .. } => {
                    // Ctrl+Z on a replay step (#669 review): the step pauses
                    // without a verdict; a later Finished/Error is a no-op.
                    self.replay_turn_ended(None);
                    // A cancelled turn drops its ratings still in flight
                    // (#631): no `CommandScored` follows, so a badge left at
                    // "rating…" would never resolve.
                    self.safety_scores
                        .retain(|_, score| !matches!(score, SafetyScore::Pending));
                }
                _ => {}
            },
            TuiEvent::Shell {
                session_id,
                event: shell_event,
                ..
            } => {
                // The user's own `!cmd` escape (#698 review): the audit
                // record is journaled from this event's captured context by
                // the runner; here only the UI follows. A shell escape is
                // not an agent turn — no replay verdict, no turn-end event.
                match shell_event {
                    filar_agent::AgentEvent::CommandFinished { .. } => {
                        // Show the command block exactly as an agent finish
                        // would, then reset the run state the old
                        // `Finished("")` used to reset. No early return: the
                        // shared epilogue restores the selected tab and marks
                        // the background session (#698 review).
                        self.handle_agent_event(TuiEvent::Agent {
                            session_id,
                            event: shell_event,
                        });
                        self.mode = AppMode::Normal;
                        self.agent_running = false;
                        self.cancellation = None;
                        self.active_session_mut().background_activity = false;
                    }
                    filar_agent::AgentEvent::Error(text) => {
                        self.push_message(ChatBlock::Error(text));
                        self.mode = AppMode::Normal;
                        self.agent_running = false;
                        self.cancellation = None;
                        self.active_session_mut().background_activity = false;
                    }
                    _ => {}
                }
            }
            TuiEvent::Thinking => {
                self.mode = AppMode::Thinking;
            }
            TuiEvent::ConfirmationRequest {
                session_id: _,
                command,
                explanation,
                destructive,
                respond_to,
            } => {
                // Finalize any streaming text before showing the dialog.
                self.streaming = false;
                auto_scroll = self.scroll == 0;
                let audit = self.pending_audit.take();
                let mut pending = PendingConfirm::new(
                    command.clone(),
                    explanation.clone(),
                    destructive,
                    respond_to,
                );
                if let Some(a) = audit {
                    pending.audit_verdict = Some(a.verdict);
                    pending.audit_reason = a.reason;
                    pending.audit_model = a.arbiter_model;
                    pending.audit_unavailable = a.unavailable;
                }
                // The fleet gate (#435): the radius is the fleet's frozen
                // composition — the same snapshot the typed call or command
                // runs on.
                let (mut radius, radius_kind, radius_context) = self.fleet_radius_details();
                // Only the members the command applies to (#718 review): a
                // switch is not asked `uname -r`, a Junos device not
                // `show running-config`.
                // Only fleets with devices: an all-SSH fleet keeps its radius
                // as it was, a canary write included.
                if let (Some(op), Some(creds)) = (
                    self.active_session().fleet.as_ref(),
                    self.active_session().fleet_credentials.as_ref(),
                ) {
                    if op.members().iter().any(|m| m.target().as_net().is_some()) {
                        radius = filar_agent::fleet_exec::applicable_radius(op, creds, &command);
                    }
                }
                pending.radius = radius;
                pending.radius_kind = radius_kind;
                pending.radius_context = radius_context;
                pending.proposal_id = self
                    .pending_proposal
                    .as_ref()
                    .filter(|(cmd, _, _)| *cmd == command)
                    .and(self.pending_proposal_id);
                pending.explanation = self.with_fleet_radius(pending.explanation);
                // A database query (#724): the gate's class, target and tags
                // stand in the window next to the SQL — only in the window of
                // the proposal the trace belongs to (#724 review).
                if let Some((pid, trace)) = self.sql_gate_trace.take() {
                    if pending.proposal_id == Some(pid) {
                        pending.explanation = if pending.explanation.is_empty() {
                            trace
                        } else {
                            format!("{}\n\n{trace}", pending.explanation)
                        };
                    }
                }
                pending.chat_password = self.contains_chat_password(&pending.command);
                self.pending_confirm = Some(pending);
                self.mode = AppMode::Confirming;
                // Reset selection to safe default (Deny).
                self.confirm_selected = false;
            }
            TuiEvent::StageConfirmationRequest {
                session_id: _,
                command,
                explanation,
                destructive,
                hosts,
                respond_to,
            } => {
                // A canary stage (#705): the radius is the stage's own hosts,
                // listed, and the user may leave some out.
                self.streaming = false;
                auto_scroll = self.scroll == 0;
                let (dummy, _) = oneshot::channel();
                let mut pending =
                    PendingConfirm::new(command.clone(), explanation, destructive, dummy);
                pending.respond_to = Some(ConfirmReply::Hosts(respond_to));
                if let Some(a) = self.pending_audit.take() {
                    pending.audit_verdict = Some(a.verdict);
                    pending.audit_reason = a.reason;
                    pending.audit_model = a.arbiter_model;
                    pending.audit_unavailable = a.unavailable;
                }
                pending.stage = Some(StagePick::new(hosts.len()));
                pending.radius = hosts;
                pending.radius_expanded = true;
                pending.radius_kind = FleetRadiusKind::Hosts;
                pending.proposal_id = self
                    .pending_proposal
                    .as_ref()
                    .filter(|(cmd, _, _)| *cmd == command)
                    .and(self.pending_proposal_id);
                pending.chat_password = self.contains_chat_password(&pending.command);
                self.pending_confirm = Some(pending);
                self.mode = AppMode::Confirming;
                self.confirm_selected = false;
            }
            TuiEvent::TransportChanged { .. } => {
                // Handled by the runner before reaching here — no-op.
            }
            TuiEvent::TransportSwapFailed { .. } => {
                // Handled by the runner before reaching here — no-op.
            }
            TuiEvent::NetPrivileged { .. } => {
                // Success only; a failure arrives as a `Notice` (#717 review).
                // `self` is the originating tab here (see above).
                if let Some(net) = self.net.as_mut() {
                    net.privileged = true;
                    let name = net.target.name.clone();
                    self.push_message(ChatBlock::System(format!(
                        "{name}: привилегированный режим (enable) включён до переподключения."
                    )));
                }
            }
            TuiEvent::CwdChanged { session_id, cwd } => {
                if let Some(idx) = self.find_session_idx(session_id) {
                    self.sessions[idx].cwd = Some(cwd);
                }
            }
            TuiEvent::PasswordNeeded { session_id, target } => {
                // The same masked entry serves an encrypted key's passphrase
                // (#480); say which one is asked for.
                if let filar_core::SshAuth::Key { path, .. } = &target.auth {
                    let key = filar_transport::resolve_key_path(path.as_deref());
                    self.push_message(ChatBlock::System(format!(
                        "Enter the passphrase for SSH key {} ({})",
                        key.display(),
                        target.name
                    )));
                }
                self.ctrl_o_pending_target = Some(target);
                self.ctrl_o_pending_session_id = Some(session_id);
                self.mode = AppMode::PasswordInput;
                self.agent_running = false;
            }
            // Dispatch above already switched to the originating session, so
            // a summary that arrives while the user is on another tab still
            // lands on the history it was made from (#377).
            TuiEvent::CompactionStarted {
                boundary, epoch, ..
            } => {
                // The boundary was computed inside the runner, so it is only
                // meaningful against the history it was computed from. The
                // epoch changes when that history is replaced or the run is
                // cancelled; the length check stays as a cheap sanity bound.
                let s = self.active_session();
                if epoch == s.history_epoch && boundary > 0 && boundary <= s.messages.len() {
                    self.active_session_mut().pending_compaction = Some(boundary);
                } else {
                    tracing::debug!(
                        boundary,
                        epoch,
                        "ignoring a reactive compaction for a history that has moved"
                    );
                }
            }
            TuiEvent::Notice { text, .. } => {
                // Feed-only: the run continues, so `agent_running`, the mode
                // and the cancellation token are all left alone.
                self.push_message(ChatBlock::System(text));
            }
            TuiEvent::FleetStatus { status, .. } => {
                // Same ordering rule as the summary: a cancelled operation
                // winding down never overwrites the count of a newer one.
                let stale = self
                    .active_session()
                    .fleet_status
                    .is_some_and(|current| current.operation > status.operation);
                if !stale {
                    self.active_session_mut().fleet_status = Some(status);
                }
                auto_scroll = false;
            }
            TuiEvent::FleetSummary { view, .. } => {
                // Panel-only (#438): the summary replaces the previous one,
                // the selection goes back to the top and nothing is expanded.
                // The feed gets nothing — its command block already has the
                // headline — and neither does the model.
                // Operation ids only grow, so an older one arriving late — a
                // cancelled run still winding down (#437) while the next one
                // already reported — never replaces the newer summary.
                let stale = self
                    .active_session()
                    .fleet_view
                    .as_ref()
                    .is_some_and(|current| current.operation > view.operation);
                // A new operation's result is shown even if the previous one
                // was closed (#811); an update of the same one is not.
                let new_operation = self
                    .active_session()
                    .fleet_view
                    .as_ref()
                    .is_none_or(|current| current.operation < view.operation);
                if new_operation {
                    self.side_panel
                        .restore(crate::side_panel::PanelContent::FleetSummary);
                }
                if !stale {
                    // A configuration comparison (#718) puts its diff in the
                    // feed too: it is the result the person asked for, and
                    // the feed is what Ctrl+S exports. The model has only
                    // the counts.
                    if let Some(diff) = view.config_diff.clone() {
                        // `push_message`: it also resets the log dedup, so a
                        // repeated log line cannot replace the diff.
                        self.push_message(ChatBlock::System(diff));
                    }
                    self.active_session_mut().fleet_view = Some(view);
                    if !is_background {
                        self.side_panel.selected = 0;
                        self.side_panel.expanded.clear();
                        self.side_panel.scroll = 0;
                    }
                }
                auto_scroll = false;
            }
            TuiEvent::HistoryCompacted {
                boundary,
                summary,
                usage,
                profile,
                epoch,
                ..
            } => {
                // Counted here, before the summary is judged: the tokens were
                // spent by the time this event exists, so an unusable summary
                // and one that no longer fits the history are both owed for.
                // This is also the only place it happens — `apply_compaction`
                // below can be reached again with the same boundary, and
                // charging from there would double the figures (#387).
                if let Some(u) = usage {
                    self.record_summary_usage(&u, profile);
                }
                if epoch != self.active_session().history_epoch {
                    info!(boundary, "discarding a compaction result of an earlier history");
                } else {
                    match summary {
                        Ok(text) => self.apply_compaction(boundary, text),
                        Err(e) => self.report_compaction_failure(e),
                    }
                }
            }
        }
        // Auto-scroll to bottom on new content (unless user scrolled up during streaming).
        if auto_scroll {
            self.scroll = 0;
        }
        // Mark background session as having new content if event went to non-active tab.
        if is_background {
            self.active_session_mut().has_new = true;
        }
        // Track awaiting confirmation.
        if self.mode == AppMode::Confirming {
            self.active_session_mut().awaiting_confirmation = true;
        } else {
            self.active_session_mut().awaiting_confirmation = false;
        }
        // Restore the original active tab — except confirm: stay on originating tab (#345).
        // In a split both windows are on screen: the request waits in its own
        // pane, and keys typed in the other one cannot answer it (#729).
        if is_confirm_request && !self.both_panes_visible(orig_active) {
            self.sync_split_focus();
        } else {
            self.active = orig_active;
        }
    }

    /// Take the pending user input (called by the runner to send to the agent).
    pub fn take_input(&mut self) -> Option<String> {
        self.pending_input.take()
    }

    /// Take pending terminal input bytes (called by the runner to write to PTY/SSH).
    pub fn take_all_term_input(&mut self) -> Vec<(SessionId, Vec<u8>)> {
        self.sessions
            .iter_mut()
            .filter_map(|s| s.pending_term_input.take().map(|bytes| (s.id, bytes)))
            .collect()
    }

    /// Take the active session's pending terminal input.
    #[cfg(test)]
    pub fn take_term_input(&mut self) -> Option<Vec<u8>> {
        self.pending_term_input.take()
    }

    /// Check and reset the interactive mode toggle flag.
    pub fn take_toggle_interactive(&mut self) -> bool {
        std::mem::take(&mut self.toggle_interactive)
    }

    /// Enter interactive terminal mode with the given terminal model.
    pub fn enter_interactive(&mut self, model: TerminalModel) {
        self.terminal = Some(model);
        self.pty_prompt_cwd = None;
        self.mode = AppMode::Interactive;
        self.push_message(ChatBlock::System(
            "Entered interactive terminal mode (Ctrl+T to switch back)".into(),
        ));
    }

    /// Exit interactive terminal mode and return to agent chat mode.
    pub fn exit_interactive(&mut self) {
        self.terminal = None;
        self.mode = AppMode::Normal;
        self.push_message(ChatBlock::System("Returned to agent mode".into()));
    }

    /// Hide the interactive view, keeping the terminal alive in the background.
    ///
    /// Queues a cwd sync so the agent executor and status bar pick up any `cd`
    /// done in the PTY (#338). The runner probes OSC 7 without closing the PTY.
    pub fn hide_interactive_view(&mut self) {
        if self.mode == AppMode::Interactive {
            let sid = self.sessions[self.active].id;
            self.pending_cwd_sync.push(sid);
            self.mode = AppMode::Normal;
            self.selection = None;
            self.mouse_drag = None;
        }
    }

    /// Show the interactive view for the active session, if a terminal exists.
    ///
    /// Queues a cwd carry so the runner can move the shell to where the agent
    /// or `!` went while the terminal was hidden (#493).
    pub fn show_interactive_view(&mut self) {
        if self.terminal.is_some() {
            let sid = self.sessions[self.active].id;
            if !self.pending_cwd_carry.contains(&sid) {
                self.pending_cwd_carry.push(sid);
            }
            self.mode = AppMode::Interactive;
            self.selection = None;
            self.mouse_drag = None;
        }
    }

    /// Scroll to the bottom (latest messages).
    pub fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
    }

    // ----- Input editing helpers (char-index based) -----

    /// Take a queued path-picker request (handled by the runner).
    pub fn take_pending_path_picker(&mut self) -> Option<crate::path_picker::PathPickerKind> {
        self.pending_path_picker.take()
    }

    /// Open the in-TUI path picker overlay.
    pub fn open_path_picker(&mut self, kind: crate::path_picker::PathPickerKind) {
        let session = &self.sessions[self.active];
        let is_remote = session.ssh_info.is_some();
        self.path_picker_kind = kind;
        self.path_picker_remote = is_remote;
        self.path_picker_dir = crate::path_picker::initial_picker_dir(&session.cwd, is_remote);
        self.path_picker_index = 0;
        self.path_picker_entries.clear();
        self.path_picker_loading = true;
        self.path_picker_error = None;
        self.path_picker_truncated = false;
        self.path_picker_visible = true;
        self.path_picker_load_token = self.path_picker_load_token.wrapping_add(1);
        // Every opening starts on the target's files; Tab switches (#668).
        self.path_picker_source = runbook_replay::PickerSource::Files;
        self.runbook_picker.error = None;
        if let Some(open) = self.pending_runbook_open.take() {
            self.finish_runbook_open(open);
        }
    }

    pub fn close_path_picker(&mut self) {
        // Closing the picker abandons a plan it was waiting for (#668).
        if self.runbook_picker.extracting.is_some() {
            self.cancel_replay_plan();
        }
        self.path_picker_source = runbook_replay::PickerSource::Files;
        self.path_picker_visible = false;
        self.path_picker_loading = false;
        self.path_picker_error = None;
        self.path_picker_entries.clear();
    }

    pub fn path_picker_navigate(&mut self, dir: String) {
        self.path_picker_dir = dir;
        self.path_picker_index = 0;
        self.path_picker_loading = true;
        self.path_picker_error = None;
        self.path_picker_load_token = self.path_picker_load_token.wrapping_add(1);
    }

    pub fn apply_path_picker_load(
        &mut self,
        entries: Vec<crate::path_picker::PathEntry>,
        truncated: bool,
        error: Option<String>,
    ) {
        self.path_picker_loading = false;
        self.path_picker_truncated = truncated;
        self.path_picker_error = error;
        // On error keep a navigable `..` row when not at root (#359).
        let entries = if self.path_picker_error.is_some() {
            Vec::new()
        } else {
            entries
        };
        self.path_picker_entries = crate::path_picker::entries_with_parent(
            &self.path_picker_dir,
            entries,
            self.path_picker_remote,
        );
        if self.path_picker_index >= self.path_picker_entries.len() {
            self.path_picker_index = self.path_picker_entries.len().saturating_sub(1);
        }
    }

    fn path_picker_activate(&mut self) {
        let Some(entry) = self
            .path_picker_entries
            .get(self.path_picker_index)
            .cloned()
        else {
            return;
        };
        let remote = self.path_picker_remote;
        if entry.name == ".." {
            if let Some(parent) = crate::path_picker::parent_path(&self.path_picker_dir, remote) {
                self.path_picker_navigate(parent);
            }
            return;
        }
        if entry.is_dir {
            // Enter opens a folder in both pickers (#483): a folder deep in
            // the tree is reached with Enter and picked with `a`.
            let path = crate::path_picker::join_path(&self.path_picker_dir, &entry.name, remote);
            self.path_picker_navigate(path);
        } else if self.path_picker_kind == crate::path_picker::PathPickerKind::File {
            let path = crate::path_picker::join_path(&self.path_picker_dir, &entry.name, remote);
            self.insert_path_string_at_cursor(&path);
            self.close_path_picker();
        }
    }

    /// `a` in the path picker (#483): insert the highlighted folder's path and
    /// close. On `..` it is the folder being shown — the only way to pick the
    /// one you have just entered. A file is ignored (Enter picks files).
    fn path_picker_pick_folder(&mut self) {
        let Some(entry) = self
            .path_picker_entries
            .get(self.path_picker_index)
            .cloned()
        else {
            return;
        };
        let path = if entry.name == ".." {
            self.path_picker_dir.clone()
        } else if entry.is_dir {
            crate::path_picker::join_path(
                &self.path_picker_dir,
                &entry.name,
                self.path_picker_remote,
            )
        } else {
            return;
        };
        self.insert_path_string_at_cursor(&path);
        self.close_path_picker();
    }

    /// Insert a path string at the input cursor (Normal / Confirming).
    pub fn insert_path_string_at_cursor(&mut self, path: &str) {
        if !matches!(self.mode, AppMode::Normal | AppMode::Confirming) {
            return;
        }
        let formatted = crate::path_picker::format_path_for_input(path);
        if formatted.is_empty() {
            return;
        }
        let text = if formatted.ends_with(' ') {
            formatted
        } else {
            format!("{formatted} ")
        };
        self.paste_text(&text);
    }

    /// Insert a filesystem path at the input cursor (Normal / Confirming).
    pub fn insert_path_at_cursor(&mut self, path: &std::path::Path) {
        self.insert_path_string_at_cursor(&path.to_string_lossy());
    }

    /// Insert a character at the cursor position.
    fn insert_char(&mut self, c: char) {
        let byte_pos = self
            .input
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        self.input.insert(byte_pos, c);
        self.cursor_pos += 1;
    }

    /// Delete the character before the cursor (backspace).
    fn backspace_at_cursor(&mut self) {
        if self.cursor_pos == 0 {
            return;
        }
        self.cursor_pos -= 1;
        let start = self
            .input
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        let end = self
            .input
            .char_indices()
            .nth(self.cursor_pos + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        self.input.replace_range(start..end, "");
    }

    /// Delete the character at the cursor (forward delete).
    fn delete_at_cursor(&mut self) {
        let char_count = self.input.chars().count();
        if self.cursor_pos >= char_count {
            return;
        }
        let start = self
            .input
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        let end = self
            .input
            .char_indices()
            .nth(self.cursor_pos + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        self.input.replace_range(start..end, "");
    }
}

// ── Pending host switch (#433) ──────────────────────────────────────

impl App {
    /// A Ctrl+O switch of tab `sid` is over: `swapped` when the transport
    /// actually changed (the runner sets the new label), otherwise the
    /// previous label comes back — the tab still runs where it ran before.
    pub fn connect_settled(&mut self, sid: SessionId, swapped: bool) {
        if let Some(idx) = self.find_session_idx(sid) {
            if let Some(previous) = self.sessions[idx].connecting.take() {
                if !swapped {
                    self.sessions[idx].target_name = previous;
                }
            }
        }
    }

    /// Settle every switch still marked in flight as abandoned.
    ///
    /// A second pane's first connection (#729) is a task of its own: only a
    /// new choice in that pane ends it.
    fn abandon_pending_connects(&mut self) {
        let active = self.sessions[self.active].id;
        if self.split_connected == Some(active) {
            self.split_connected = None;
        }
        if self.split_connecting == Some(active) {
            self.split_connecting = None;
            self.abandoned_panes.push(active);
        }
        let ids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|s| s.connecting.is_some() && self.split_connecting != Some(s.id))
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.connect_settled(id, false);
        }
    }

    /// While the active tab is switching hosts, refuse what would run on its
    /// old executor under the new host's name. Returns `true` when handled.
    fn handle_connecting_key(&mut self, key: &crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if self.connecting.is_none() || self.mode != AppMode::Normal {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let send = key.code == KeyCode::Enter && !ctrl && !self.input.trim().is_empty();
        let terminal = ctrl && matches!(key.code, KeyCode::Char('t' | 'е'));
        let picker = ctrl
            && key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'f') || c.eq_ignore_ascii_case(&'d') || c == 'а' || c == 'в');
        if !(send || terminal || picker) {
            return false;
        }
        let host = self.target_name.trim_start_matches('~').to_string();
        self.push_message(ChatBlock::System(format!(
            "Still connecting to {host}: nothing was run (input kept)."
        )));
        self.scroll = 0;
        true
    }
}

/// An app in the fleet layer over three `web` hosts, with `view` as the
/// last operation's summary (#438). For tests across the crate.
#[cfg(test)]
pub(crate) fn test_fleet_app(view: filar_agent::fleet_view::FleetView) -> App {
    let target = |name: &str| filar_core::SshTarget {
        name: name.into(),
        host: format!("{name}.example"),
        port: 22,
        user: "ops".into(),
        auth: filar_core::SshAuth::Key {
            path: None,
            passphrase: None,
        },
        host_key_policy: filar_core::HostKeyPolicy::Tofu,
        tags: vec!["web".into()],
    };
    let mut app = App::new("local".into(), CommandConfirmMode::Always);
    app.ssh_targets = vec![target("web-1"), target("web-2"), target("web-3")];
    app.host_groups = vec![filar_core::HostGroup {
        name: "web".into(),
        match_tags: vec!["web".into()],
        ..Default::default()
    }];
    app.enter_fleet("web");
    app.active_session_mut().fleet_view = Some(view);
    app
}

/// A summary of four hosts: two agree, one differs with a long multi-line
/// answer, one never answered, one is not applicable. For tests (#438).
#[cfg(test)]
pub(crate) fn test_fleet_view() -> filar_agent::fleet_view::FleetView {
    use filar_agent::fleet_result::HostState;
    use filar_agent::fleet_view::{FleetView, GroupRole, ViewDropped, ViewGroup};
    let op = filar_core::FleetOperation::open(
        &filar_core::HostGroup::default(),
        &[] as &[filar_core::SshTarget],
    );
    FleetView {
        canary: None,
        config_diff: None,
        operation: op.id(),
        source: op.id(),
        command: "cat /etc/os-release".into(),
        headline: "operation #9: 3 of 5 hosts answered, 1 did not answer — 2 ok, 1 differs, 1 no contact, 1 n/a".into(),
        groups: vec![
            ViewGroup {
                hosts: vec!["web-1".into(), "web-2".into()],
                sample: "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"".into(),
                role: GroupRole::Baseline,
                exits: vec![Some(0), Some(0)],
            },
            ViewGroup {
                hosts: vec!["web-3".into()],
                sample: format!("PRETTY_NAME=\"Ubuntu {}\"\nVERSION_ID=\"22.04\"\nID=ubuntu", "x".repeat(120)),
                role: GroupRole::Differs,
                exits: vec![Some(0)],
            },
        ],
        dropped: vec![
            ViewDropped { host: "db-1".into(), state: HostState::NoContact, exit_code: None, reason: None },
            ViewDropped { host: "win-1".into(), state: HostState::NotApplicable, exit_code: None, reason: None },
        ],
    }
}

// ── Fleet layer (#432) ──────────────────────────────────────────────

/// A single-host feature the fleet refuses (#434), each with its reason and
/// the way to get it anyway — never a silent no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetRefusal {
    /// `Ctrl+T`: a PTY on twelve machines is meaningless.
    Terminal,
    /// `!cmd`: a shell escape runs on one host.
    ShellEscape,
    /// `Ctrl+P`: a password belongs to one host's login.
    Password,
    /// `Ctrl+Shift+F/D`, `/`-picker: whose directory to browse?
    PathPicker,
    /// `F3`: a saved session is one tab's conversation.
    SessionRestore,
}

impl FleetRefusal {
    /// One-line explanation with the alternative. Kept under 80 columns: a
    /// system block renders as one line.
    pub fn explanation(self) -> &'static str {
        match self {
            FleetRefusal::Terminal => {
                "Terminal is per host: open one with Ctrl+O, then Ctrl+T there."
            }
            FleetRefusal::ShellEscape => {
                "!cmd runs on one host: open it with Ctrl+O and run it there."
            }
            FleetRefusal::Password => {
                "Passwords are per host: store it in the OS keyring, or use Ctrl+O."
            }
            FleetRefusal::PathPicker => "Paths differ per host: open one with Ctrl+O to browse it.",
            FleetRefusal::SessionRestore => {
                "Session restore is per tab: press F3 on an ordinary tab."
            }
        }
    }
}

/// Opening feed lines of a fleet session: who takes part, under which
/// limits, and what the layer can and cannot do yet. One system block per
/// line — a system block renders as a single line.
fn fleet_intro(
    op: &filar_core::FleetOperation,
    creds: &filar_agent::fleet_creds::FleetCredentials,
) -> Vec<String> {
    let policy = fleet_policy_label(op.policy());
    let mut lines = vec![format!(
        "Fleet: {} — {} host(s), {policy}, up to {} at a time, {}s per host.",
        op.group_name(),
        op.len(),
        op.max_parallel(),
        op.per_host_timeout().as_secs(),
    )];
    if op.is_empty() {
        lines.push("The group matches no hosts right now.".into());
    } else {
        let names = creds.participants(op);
        if names.is_empty() {
            lines.push("No host has credentials: nothing will run.".into());
        } else {
            lines.push(format!("Hosts: {}", names.join(", ")));
        }
        // A host without its own credentials drops out rather than asking
        // for twelve passwords in a row (#436).
        let skipped: Vec<String> = creds
            .skipped(op)
            .into_iter()
            .map(|(name, why)| format!("{name} ({why})"))
            .collect();
        if !skipped.is_empty() {
            lines.push(format!("Skipped, no credentials: {}", skipped.join(", ")));
        }
        // Saving a password helps only a host whose password is missing,
        // not one whose credential store could not be consulted.
        let missing_password = creds
            .skipped(op)
            .iter()
            .any(|(_, why)| *why == filar_agent::fleet_creds::MissingCredentials::NoPassword);
        if missing_password {
            lines.push(format!(
                "Save a password in the launcher (keyring {}), then reopen.",
                filar_agent::fleet_creds::target_secret_name("<host>")
            ));
        }
        // A network device's password lives under its own name (#718).
        let net_skipped = |reason: filar_agent::fleet_creds::MissingCredentials| {
            creds.skipped(op).iter().any(|(name, why)| {
                *why == reason
                    && op.members().iter().any(|m| m.name() == *name && m.target().as_net().is_some())
            })
        };
        if net_skipped(filar_agent::fleet_creds::MissingCredentials::NoPassword) {
            lines.push(
                "Network device: store its password in the OS keyring as net_target:<device> \
                 (service filar), then reopen."
                    .into(),
            );
        }
        // Storing a password does not help here: the source must change.
        if net_skipped(filar_agent::fleet_creds::MissingCredentials::PasswordSourceNotForFleet) {
            lines.push(
                "Network device with password_source env or secret_provider: set \
                 password_source = \"keyring\", store net_target:<device>, restart filar."
                    .into(),
            );
        }
        // The launcher cannot store a key passphrase; `--target` offers to.
        let missing_passphrase = creds
            .skipped(op)
            .iter()
            .any(|(_, why)| *why == filar_agent::fleet_creds::MissingCredentials::NoPassphrase);
        if missing_passphrase {
            lines.push(format!(
                "Encrypted key: run `filar --target <host>` once and save its passphrase \
                 (keyring {}), then reopen.",
                filar_core::ssh_key_passphrase_name("<host>")
            ));
        }
        lines.push("Fixed at entry: retagging does not change the fleet.".into());
    }
    lines.push("Ask read-only questions: one approval runs a command on every host.".into());
    lines.push("Ctrl+W: close fleet · Ctrl+N: new tab · Ctrl+Tab: back to tabs".into());
    lines
}

/// The policy as the fleet intro states it. A canary group (#705) writes in
/// two stages, each confirmed on its own; reads work as in a read-only group.
fn fleet_policy_label(policy: filar_core::HostGroupPolicy) -> &'static str {
    match policy {
        filar_core::HostGroupPolicy::ReadOnly => "read-only",
        filar_core::HostGroupPolicy::Canary => {
            "canary (a change runs on the canary host first, then on the rest — each stage confirmed)"
        }
    }
}

/// Opening feed lines of a discovered or restored Kubernetes fleet.
fn kube_fleet_intro(op: &filar_core::FleetOperation) -> Vec<String> {
    let kind = fleet_radius_kind(op);
    let policy = fleet_policy_label(op.policy());
    let mut lines = vec![format!(
        "Fleet: {} — {} {}, {policy}, up to {} at a time, {}s per member.",
        op.group_name(),
        op.len(),
        kind.noun(op.len()),
        op.max_parallel(),
        op.per_host_timeout().as_secs(),
    )];
    if op.is_empty() {
        lines.push("The group matches no Kubernetes members right now.".into());
    } else {
        lines.push(format!(
            "Members: {}",
            op.members()
                .iter()
                .map(|member| member.name())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        lines.push(
            "Fixed at entry: new pods do not join; vanished pods stay in the summary.".into(),
        );
    }
    lines.push(format!(
        "Ask read-only questions: one approval runs a typed request on every {}.",
        kind.noun(2)
    ));
    lines.push("Ctrl+W: close fleet · Ctrl+N: new tab · Ctrl+Tab: back to tabs".into());
    lines
}

impl App {
    /// Indices of the ordinary tabs — every session but the fleet's and a
    /// split's second pane (#728) — in tab order. These are what tab numbers and `Ctrl+Tab` walk.
    pub fn tab_indices(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.fleet.is_none() && !self.is_split_pane(s.id))
            .map(|(i, _)| i)
            .collect()
    }

    /// Index of the fleet session, if a fleet is open (shown or not).
    pub fn fleet_index(&self) -> Option<usize> {
        self.sessions.iter().position(|s| s.fleet.is_some())
    }

    /// Whether the fleet layer is on screen.
    pub fn in_fleet(&self) -> bool {
        self.sessions[self.active].fleet.is_some()
    }

    /// Whether the active fleet uses typed Kubernetes calls.
    pub fn in_kube_fleet(&self) -> bool {
        let session = self.active_session();
        session.fleet.as_ref().is_some_and(is_kube_fleet)
            || session.fleet_saved_targets.as_ref().is_some_and(|targets| {
                targets.iter().any(|target| {
                    matches!(
                        target,
                        filar_core::FleetTarget::KubePod(_)
                            | filar_core::FleetTarget::KubeCluster(_)
                    )
                })
            })
    }

    /// The open fleet operation, shown or not.
    pub fn fleet(&self) -> Option<&filar_core::FleetOperation> {
        self.fleet_index()
            .and_then(|i| self.sessions[i].fleet.as_ref())
    }

    /// Enter the fleet layer over the group `group_name` (#432).
    ///
    /// The group's hosts are selected here, once (#426): the fleet keeps the
    /// composition it was entered with. Re-entering the same group resumes
    /// the open fleet; another group replaces it — one fleet at a time.
    /// Returns whether the fleet layer is now on screen.
    pub fn enter_fleet(&mut self, group_name: &str) -> bool {
        let Some(group) = self
            .host_groups
            .iter()
            .find(|g| g.name == group_name)
            .cloned()
        else {
            self.push_message(ChatBlock::System(format!(
                "Unknown host group: {group_name}"
            )));
            return false;
        };
        self.remember_return_tab();
        // Single-host overlays opened on a tab must not act on the fleet.
        self.session_select_visible = false;
        if self.path_picker_visible {
            self.close_path_picker();
        }
        if let Some(fi) = self.fleet_index() {
            let resume = !self.sessions[fi].kube_fleet_failed
                && self.sessions[fi]
                    .fleet
                    .as_ref()
                    .map(|fleet| fleet.group_name())
                    == Some(group_name);
            if resume {
                self.active = fi;
                self.sync_confirm_mode();
                return true;
            }
            self.close_fleet_session(fi);
        }
        if group.kube.is_some() {
            return self.enter_kube_fleet(group);
        }
        // SSH hosts and network devices (#718), in config order: the group's
        // tag rule picks from both.
        let op = filar_core::FleetOperation::open(&group, &self.fleet_candidates());
        let base = &self.sessions[self.active];
        let mut session = Session::new(format!("fleet:{}", group.name), base.confirm_mode);
        session.llm_profile = op
            .llm_profile()
            .map(str::to_string)
            .or_else(|| base.llm_profile.clone());
        // Each host's own secret, looked up once, now (#436).
        let creds =
            filar_agent::fleet_creds::FleetCredentials::resolve(&op, &*self.credential_store);
        session.messages = fleet_intro(&op, &creds)
            .into_iter()
            .map(ChatBlock::System)
            .collect();
        session.cwd = None;
        session.fleet = Some(op);
        session.fleet_credentials = Some(creds);
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        self.sync_confirm_mode();
        true
    }

    /// Queue asynchronous discovery before a Kubernetes fleet can accept input.
    fn enter_kube_fleet(&mut self, group: filar_core::HostGroup) -> bool {
        let op = filar_core::FleetOperation::from_targets(&group, &[]);
        let base = &self.sessions[self.active];
        let mut session = Session::new(format!("fleet:{}", group.name), base.confirm_mode);
        session.llm_profile = op
            .llm_profile()
            .map(str::to_string)
            .or_else(|| base.llm_profile.clone());
        session.messages = vec![ChatBlock::System(format!(
            "Discovering Kubernetes fleet {}…",
            group.name
        ))];
        session.cwd = None;
        session.fleet = Some(op.clone());
        let session_id = session.id;
        let connection_id = self.next_kube_id();
        let cancellation = CancellationToken::new();
        session.fleet_connection_id = Some(connection_id);
        session.cancellation = Some(cancellation.clone());
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        self.pending_kube_fleets.push(KubeFleetRequest {
            session_id,
            connection_id,
            operation: op,
            discover: true,
            cancellation,
        });
        self.sync_confirm_mode();
        true
    }

    /// The device session of tab `sid` is no longer privileged (#717
    /// review): it reconnected in the login mode. Clears the badge and says
    /// so; privileged mode is entered again only with `!enable`.
    pub fn net_privilege_lost(&mut self, sid: SessionId) {
        let Some(idx) = self.find_session_idx(sid) else { return };
        let Some(net) = self.sessions[idx].net.as_mut() else { return };
        if !net.privileged {
            return;
        }
        net.privileged = false;
        let name = net.target.name.clone();
        self.sessions[idx].messages.push(ChatBlock::System(format!(
            "{name}: сессия переподключилась, привилегированный режим снят; снова — `!enable`."
        )));
    }

    /// Every configured target a fleet can be made of: SSH hosts, then
    /// network devices (#718), each in config order.
    fn fleet_candidates(&self) -> Vec<filar_core::FleetTarget> {
        self.ssh_targets
            .iter()
            .cloned()
            .map(filar_core::FleetTarget::Ssh)
            .chain(self.net_targets.iter().cloned().map(filar_core::FleetTarget::from))
            .collect()
    }

    /// Reopen a saved fleet session as the fleet layer (#442).
    ///
    /// The composition comes from the session, not from the group's tag rule
    /// today: a host retagged since keeps its place, a newly tagged one does
    /// not join, and a saved host the config no longer has is named in the
    /// feed and kept in [`Session::fleet_missing`] instead of vanishing. A
    /// group that is gone from the config still restores — with default
    /// limits, and said so — because the hosts, not the group, are what the
    /// saved summary is about. Returns whether the fleet layer is on screen.
    pub fn restore_fleet(&mut self, saved: filar_core::Session) -> bool {
        let Some(snapshot) = saved.fleet.clone() else {
            return false;
        };
        let configured = self
            .host_groups
            .iter()
            .find(|g| g.name == snapshot.group)
            .cloned();
        let group_gone = configured.is_none();
        let group = configured.unwrap_or_else(|| filar_core::HostGroup {
            name: snapshot.group.clone(),
            ..Default::default()
        });
        self.remember_return_tab();
        self.session_select_visible = false;
        if self.path_picker_visible {
            self.close_path_picker();
        }
        if let Some(fi) = self.fleet_index() {
            self.close_fleet_session(fi);
        }
        let kubernetes = group.kube.is_some()
            || snapshot.targets.iter().any(|target| {
                matches!(
                    target,
                    filar_core::FleetTarget::KubePod(_) | filar_core::FleetTarget::KubeCluster(_)
                )
            });
        let mut targets = self.fleet_candidates();
        targets.extend(
            snapshot
                .targets
                .iter()
                .filter(|target| {
                    let cluster = match target {
                        filar_core::FleetTarget::KubePod(pod) => &pod.cluster,
                        filar_core::FleetTarget::KubeCluster(scope) => &scope.cluster,
                        filar_core::FleetTarget::Ssh(_) | filar_core::FleetTarget::Net(_) => {
                            return false
                        }
                    };
                    self.kube_clusters
                        .iter()
                        .any(|configured| configured.name == *cluster)
                })
                .cloned(),
        );
        let (op, missing) =
            filar_core::FleetOperation::restore(&group, &snapshot.targets, &targets);
        let base = &self.sessions[self.active];
        // The stricter of the saved dialogue's mode and the tab's: a restore
        // may tighten the confirm gate, never loosen it (review).
        let mode = saved
            .confirm_mode
            .map_or(base.confirm_mode, |m| m.strictest(base.confirm_mode));
        let mut session = Session::new(format!("fleet:{}", group.name), mode);
        session.llm_profile = saved
            .llm_profile
            .clone()
            .or_else(|| op.llm_profile().map(str::to_string))
            .or_else(|| base.llm_profile.clone());
        let creds = (!kubernetes).then(|| {
            filar_agent::fleet_creds::FleetCredentials::resolve(&op, &*self.credential_store)
        });

        let mut messages = saved.messages;
        let restore_source = if kubernetes {
            "members from the session, not from current selectors"
        } else {
            "hosts from the session, not from current tags"
        };
        messages.push(ChatBlock::System(format!(
            "Fleet session restored ({}): {restore_source}.",
            saved.timestamp
        )));
        if group_gone {
            messages.push(ChatBlock::System(format!(
                "Group {} is no longer in the config: default limits apply.",
                group.name
            )));
        }
        if !missing.is_empty() {
            messages.push(ChatBlock::System(format!(
                "No longer in the config, not asked: {}",
                missing.join(", ")
            )));
        }
        if let Some(creds) = &creds {
            messages.extend(fleet_intro(&op, creds).into_iter().map(ChatBlock::System));
        } else {
            messages.push(ChatBlock::System(format!(
                "Reconnecting Kubernetes fleet {}…",
                group.name
            )));
        }
        session.messages = messages;
        session.folded_history = saved.folded_history;
        session.input_history = saved.input_history;
        session.tokens_in = saved.tokens_in;
        session.tokens_out = saved.tokens_out;
        session.cost_usd = saved.cost_usd;
        session.per_profile = saved.per_profile;
        session.last_served_model = saved.last_served_model;
        session.model_per_profile = saved.model_per_profile;
        session.cwd = None;
        session.fleet = Some(op.clone());
        session.fleet_credentials = creds;
        session.fleet_missing = missing;
        session.fleet_saved_targets = Some(snapshot.targets);
        session.fleet_saved_id = Some(saved.id);
        let session_id = session.id;
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        if kubernetes {
            let connection_id = self.next_kube_id();
            let cancellation = CancellationToken::new();
            let session = self.active_session_mut();
            session.fleet_connection_id = Some(connection_id);
            session.cancellation = Some(cancellation.clone());
            self.pending_kube_fleets.push(KubeFleetRequest {
                session_id,
                connection_id,
                operation: op,
                discover: false,
                cancellation,
            });
        }
        self.sync_confirm_mode();
        true
    }

    /// Whether a fleet discovery/API-binding result still belongs to its session.
    pub fn kube_fleet_connection_is_current(&self, sid: SessionId, connection_id: u64) -> bool {
        self.sessions
            .iter()
            .any(|session| session.id == sid && session.fleet_connection_id == Some(connection_id))
    }

    /// Apply discovered or restored Kubernetes membership and its live operation.
    pub fn complete_kube_fleet(
        &mut self,
        sid: SessionId,
        connection_id: u64,
        operation: &filar_core::FleetOperation,
    ) -> bool {
        let Some(session) = self.sessions.iter_mut().find(|session| {
            session.id == sid && session.fleet_connection_id == Some(connection_id)
        }) else {
            return false;
        };
        session.fleet = Some(operation.clone());
        session.fleet_connection_id = None;
        session.kube_fleet_failed = false;
        session.cancellation = None;
        session.messages.extend(
            kube_fleet_intro(operation)
                .into_iter()
                .map(ChatBlock::System),
        );
        session.message_rev += 1;
        true
    }

    /// Surface a discovery/connection failure without replacing saved membership.
    pub fn fail_kube_fleet(&mut self, sid: SessionId, connection_id: u64, error: String) {
        let Some(session) = self.sessions.iter_mut().find(|session| {
            session.id == sid && session.fleet_connection_id == Some(connection_id)
        }) else {
            return;
        };
        session.fleet_connection_id = None;
        session.kube_fleet_failed = true;
        session.cancellation = None;
        session.messages.push(ChatBlock::Error(format!(
            "Kubernetes fleet is not ready: {error}. Select the group again with Ctrl+O to retry."
        )));
        session.message_rev += 1;
    }

    /// Leave the fleet layer for the tab it was entered from, keeping the
    /// fleet open in the background.
    pub fn leave_fleet_view(&mut self) {
        if self.in_fleet() {
            self.active = self.return_tab_index();
            self.sessions[self.active].has_new = false;
            self.sync_confirm_mode();
        }
    }

    /// Close the fleet and return to the tab it was entered from. The tabs
    /// are left exactly as they were.
    pub fn exit_fleet(&mut self) {
        if let Some(fi) = self.fleet_index() {
            self.close_fleet_session(fi);
        }
    }

    fn remember_return_tab(&mut self) {
        if !self.in_fleet() {
            self.fleet_return = Some(self.sessions[self.active_tab_index()].id);
        }
    }

    /// The tab to come back to: the one the fleet was entered from if it is
    /// still open, else the first ordinary tab.
    fn return_tab_index(&self) -> usize {
        let tabs = self.tab_indices();
        self.fleet_return
            .and_then(|id| self.find_session_idx(id))
            .filter(|i| tabs.contains(i))
            .or_else(|| tabs.first().copied())
            .map_or(0, |i| self.focused_session_of_tab(i))
    }

    fn close_fleet_session(&mut self, fi: usize) {
        let was_active = self.active == fi;
        let active_id = self.sessions[self.active].id;
        if let Some(ref token) = self.sessions[fi].cancellation {
            token.cancel();
        }
        let sid = self.sessions[fi].id;
        self.sessions.remove(fi);
        self.closed_ids.push(sid);
        self.active = if was_active {
            self.return_tab_index()
        } else {
            self.find_session_idx(active_id).unwrap_or(0)
        };
        self.sync_confirm_mode();
    }

    /// Members a request in the active session runs on, or nothing outside a fleet.
    /// SSH members without credentials are excluded (#436).
    pub fn fleet_radius(&self) -> Vec<String> {
        self.fleet_radius_details().0
    }

    /// Frozen member names and their display metadata for the confirmation gate.
    fn fleet_radius_details(&self) -> (Vec<String>, FleetRadiusKind, Option<String>) {
        let session = self.active_session();
        match (&session.fleet, &session.fleet_credentials) {
            (Some(op), Some(creds)) => (creds.participants(op), FleetRadiusKind::Hosts, None),
            (Some(op), None) if is_kube_fleet(op) => (
                op.members().iter().map(|member| member.name()).collect(),
                fleet_radius_kind(op),
                kube_radius_context(op),
            ),
            _ => (Vec::new(), FleetRadiusKind::Hosts, None),
        }
    }

    /// In Explain mode (F2) in a fleet, the explanation names the radius
    /// (#435): what is explained is the command on these hosts, and the
    /// transcript keeps that. Unchanged anywhere else.
    fn with_fleet_radius(&self, explanation: String) -> String {
        let (radius, kind, _) = self.fleet_radius_details();
        if radius.is_empty() || self.active_session().confirm_mode != CommandConfirmMode::Explain {
            return explanation;
        }
        let line = format!(
            "on {} {}: {}",
            radius.len(),
            kind.noun(radius.len()),
            radius.join(", ")
        );
        if explanation.is_empty() {
            format!("Runs {line}.")
        } else {
            format!("{explanation} (runs {line})")
        }
    }

    /// Explain that a single-host feature is not available in the fleet.
    fn fleet_refusal(&mut self, feature: FleetRefusal) {
        self.push_message(ChatBlock::System(feature.explanation().into()));
        self.scroll = 0;
    }

    /// Keys the fleet layer refuses (#432): nothing here may run on a host
    /// until the fleet has its own executor. Returns `true` when handled.
    fn handle_fleet_key(&mut self, key: &crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if !self.in_fleet() || self.mode != AppMode::Normal {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let is = |en: char, ru: char| {
            ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&en) || c == ru)
        };
        if key.code == KeyCode::Enter && !ctrl && self.input.trim_start().starts_with('!') {
            self.fleet_refusal(FleetRefusal::ShellEscape);
            return true;
        }
        if is('t', 'е') && !shift {
            self.fleet_refusal(FleetRefusal::Terminal);
            return true;
        }
        if is('p', 'з') && !shift {
            self.fleet_refusal(FleetRefusal::Password);
            return true;
        }
        if shift && (is('f', 'а') || is('d', 'в')) {
            self.fleet_refusal(FleetRefusal::PathPicker);
            return true;
        }
        false
    }
}

// ── Side panel: operations → hosts (#431) ───────────────────────────

/// Lines of output tail kept per host for the side panel.
const OPS_TAIL_LINES: usize = 200;

impl App {
    /// Refresh [`App::operations`] from the agent's background-job registry.
    ///
    /// Reads in-memory state only — no command reaches any host (see
    /// [`filar_agent::background::JobSnapshot`]). Returns whether anything
    /// changed, so the caller redraws only then.
    pub fn refresh_operations(&mut self) -> bool {
        self.refresh_operations_with(|sid| {
            filar_agent::background::snapshot(&sid.0.to_string(), OPS_TAIL_LINES)
        })
    }

    /// Labels of every tab in order, as the tab bar shows them (#617):
    /// [`SessionState::tab_label`] cut to [`MAX_TAB_LABEL_WIDTH`] columns, and
    /// a repeated label numbered from its second occurrence (`… #2`), so tabs
    /// on the same target stay distinguishable.
    pub fn tab_labels(&self) -> Vec<String> {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut labels = vec![String::new(); self.sessions.len()];
        // A split's second pane is numbered after the tabs, so opening or
        // closing it never renames one (#728).
        let (panes, tabs): (Vec<usize>, Vec<usize>) =
            (0..self.sessions.len()).partition(|&i| self.is_split_pane(self.sessions[i].id));
        for i in tabs.into_iter().chain(panes) {
            let label = truncate_label(&self.sessions[i].tab_label(i), MAX_TAB_LABEL_WIDTH);
            let count = seen.entry(label.clone()).or_insert(0);
            *count += 1;
            labels[i] = if *count == 1 {
                label
            } else {
                format!("{label} #{count}")
            };
        }
        labels
    }

    /// [`App::refresh_operations`] with the job source injected (tests).
    ///
    /// The agent's session id for a tab is the tab's [`SessionId`] as a
    /// string (see the runner's agent builder); operations are listed in
    /// tab order, oldest job first within a tab.
    pub fn refresh_operations_with<F>(&mut self, mut fetch: F) -> bool
    where
        F: FnMut(SessionId) -> Vec<filar_agent::background::JobSnapshot>,
    {
        let mut ops = Vec::new();
        let labels = self.tab_labels();
        for (s, host) in self.sessions.iter().zip(labels) {
            ops.extend(crate::ops::from_background_jobs(s.id, &host, fetch(s.id)));
            // Copies from the file panels (#536) are operations of the tab
            // they were started from.
            ops.extend(
                self.file_copies
                    .iter()
                    .filter(|c| c.session == s.id && c.running())
                    .map(crate::file_panels::FileCopy::operation),
            );
        }
        if ops == self.operations {
            return false;
        }
        // Keep the selection on the same host of the same operation: a job
        // appearing in an earlier tab inserts rows above it, and following
        // the numeric index would silently switch the tail being watched.
        let selected_key = self.selected_row_key();
        self.operations = ops;
        let rows = crate::side_panel::tree_rows(&self.operations);
        match selected_key.and_then(|key| rows.iter().position(|r| self.row_key(*r) == key)) {
            Some(i) => self.side_panel.selected = i,
            None => self.side_panel.clamp(rows.len()),
        }
        true
    }

    /// Identity of the selected tree row: tab, operation id and — for a host
    /// row — the host's position in the operation.
    fn selected_row_key(&self) -> Option<(SessionId, String, Option<usize>)> {
        let rows = crate::side_panel::tree_rows(&self.operations);
        rows.get(self.side_panel.selected).map(|r| self.row_key(*r))
    }

    fn row_key(&self, row: crate::side_panel::TreeRow) -> (SessionId, String, Option<usize>) {
        use crate::side_panel::TreeRow;
        let (op, host) = match row {
            TreeRow::Operation(op) => (op, None),
            TreeRow::Host(op, host) => (op, Some(host)),
        };
        let op = &self.operations[op];
        (op.session, op.id.clone(), host)
    }

    /// Whether the side panel still needs refreshing: an operation is
    /// running, or a finished local job's output is still being drained. The
    /// runner polls the registry only then, so an idle TUI stays idle.
    pub fn operations_need_refresh(&self) -> bool {
        self.operations.iter().any(|op| {
            op.state() == crate::ops::HostOpState::Running || op.hosts.iter().any(|h| !h.settled)
        })
    }

    /// Whether the ages the panel shows ("12m", "output 20s ago") are due for
    /// a redraw: once a second, and only while a background job runs (#821).
    /// A quiet job changes nothing else, so nothing else would redraw it.
    pub fn job_clock_due(&mut self, now: Instant) -> bool {
        let running = self.operations.iter().any(|op| {
            op.hosts
                .iter()
                .any(|h| h.times.is_some() && h.state == crate::ops::HostOpState::Running)
        });
        if !running {
            self.job_clock = None;
            return false;
        }
        let due = self
            .job_clock
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1));
        if due {
            self.job_clock = Some(now);
        }
        due
    }

    /// What the side panel shows right now (#438): the fleet's difference
    /// table in the fleet layer once an operation has run there, the
    /// operations tree everywhere else.
    pub fn panel_content(&self) -> crate::side_panel::PanelContent {
        if self.in_fleet() && self.active_session().fleet_view.is_some() {
            crate::side_panel::PanelContent::FleetSummary
        } else {
            crate::side_panel::PanelContent::Operations
        }
    }

    /// Whether the panel has something to show, so a wide terminal docks it.
    pub fn panel_has_content(&self) -> bool {
        match self.panel_content() {
            crate::side_panel::PanelContent::FleetSummary => true,
            crate::side_panel::PanelContent::Operations => !self.operations.is_empty(),
        }
    }

    /// Selectable rows of what the panel shows.
    fn panel_rows(&self) -> usize {
        match (
            self.panel_content(),
            self.active_session().fleet_view.as_ref(),
        ) {
            (crate::side_panel::PanelContent::FleetSummary, Some(view)) => {
                crate::side_panel::summary_rows(view).len()
            }
            _ => crate::side_panel::tree_rows(&self.operations).len(),
        }
    }

    /// Operation counts for the status-bar counter.
    pub fn operation_counts(&self) -> crate::ops::OpCounts {
        crate::ops::OpCounts::of(&self.operations)
    }

    /// Keys of the side panel. Returns `true` when the key was consumed.
    ///
    /// `^J` toggles the panel in every mode but Interactive (where keys
    /// belong to the remote PTY) and PasswordInput. While the panel is
    /// open it owns `Esc` (close) and `Up`/`Down` (selection); everything
    /// else falls through, so typing continues while jobs are watched.
    fn handle_side_panel_key(&mut self, key: &crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if matches!(self.mode, AppMode::Interactive | AppMode::PasswordInput) {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // ЙЦУКЕН: J = о.
        // A raw-mode terminal delivers Ctrl+J as LF, which crossterm reports
        // as `Char('j')` + CONTROL; accept a literal `'\n'` too in case a
        // console hands the control character through unmapped.
        if ctrl && matches!(key.code, KeyCode::Char('j' | 'о' | '\n')) {
            self.side_panel.toggle(self.panel_content());
            return true;
        }
        if !self.side_panel.open {
            return false;
        }
        // A confirmation taller than the screen owns the scroll keys (#658).
        if self.mode == AppMode::Confirming
            && self.pending_confirm.as_ref().is_some_and(|p| p.scrolls())
            && matches!(
                key.code,
                KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
            )
        {
            return false;
        }
        let rows = self.panel_rows();
        match key.code {
            KeyCode::Esc => self.side_panel.close(self.panel_content()),
            // Expand / collapse the selected group of the fleet summary
            // (#438). Only there: in the operations tree these keys are not
            // the panel's and fall through to the input line.
            // Scroll the summary's body by a few lines (#438).
            KeyCode::PageDown
                if self.panel_content() == crate::side_panel::PanelContent::FleetSummary =>
            {
                self.side_panel.scroll = self.side_panel.scroll.saturating_add(5);
                true
            }
            KeyCode::PageUp
                if self.panel_content() == crate::side_panel::PanelContent::FleetSummary =>
            {
                self.side_panel.scroll = self.side_panel.scroll.saturating_sub(5);
                true
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Left
                if self.panel_content() == crate::side_panel::PanelContent::FleetSummary =>
            {
                let selected = self.side_panel.selected;
                let group = self.active_session().fleet_view.as_ref().and_then(|view| {
                    match crate::side_panel::summary_rows(view).get(selected) {
                        Some(crate::side_panel::SummaryRow::Group(g)) => Some(*g),
                        _ => None,
                    }
                });
                if let Some(g) = group {
                    match key.code {
                        KeyCode::Right => {
                            self.side_panel.expanded.insert(g);
                        }
                        KeyCode::Left => {
                            self.side_panel.expanded.remove(&g);
                        }
                        _ => self.side_panel.toggle_expanded(g),
                    }
                }
                true
            }
            KeyCode::Up => {
                self.side_panel.move_selection(-1, rows);
                true
            }
            KeyCode::Down => {
                self.side_panel.move_selection(1, rows);
                true
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// SSH command parser
// ---------------------------------------------------------------------------

/// Parse an SSH command like `ssh user@host` or `ssh user@host -p 2222`.
/// Returns `Some((user, host, port))` on success, `None` if not a valid SSH command.
fn parse_ssh_command(cmd: &str) -> Option<(String, String, u16)> {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    if parts.is_empty() || parts[0] != "ssh" {
        return None;
    }

    let mut port: u16 = 22;
    let mut user_host: Option<&str> = None;

    let mut i = 1;
    while i < parts.len() {
        if parts[i] == "-p" {
            // Next argument is the port.
            if i + 1 < parts.len() {
                port = parts[i + 1].parse().ok()?;
                i += 2;
            } else {
                return None;
            }
        } else if parts[i].starts_with("-p") {
            // -pPORT format (e.g. -p2222).
            port = parts[i][2..].parse().ok()?;
            i += 1;
        } else if !parts[i].starts_with('-') {
            // First non-flag argument is user@host.
            user_host = Some(parts[i]);
            i += 1;
        } else {
            // Skip unknown flags.
            i += 1;
        }
    }

    let user_host = user_host?;
    let (user, host) = user_host.split_once('@')?;

    if user.is_empty() || host.is_empty() {
        return None;
    }

    Some((user.to_string(), host.to_string(), port))
}

fn local_cwd() -> Option<String> {
    std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
}

/// Truncate a path from the left so the status bar stays compact.
fn truncate_pwd(pwd: &str, max: usize) -> String {
    let chars: Vec<char> = pwd.chars().collect();
    if chars.len() <= max {
        pwd.to_string()
    } else {
        format!(
            "…{}",
            chars[chars.len() - (max.saturating_sub(1))..]
                .iter()
                .collect::<String>()
        )
    }
}

/// Parse `user@host[:port]` (the persisted `ssh_info` format) into
/// `(user, host, port)`. The port defaults to 22 when omitted. IPv6 addresses
/// in square brackets are supported, with or without a port
/// (`user@[::1]`, `user@[::1]:22`).
fn parse_ssh_info(info: &str) -> Option<(String, String, u16)> {
    let (user, host_port) = info.split_once('@')?;
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        // Bracketed IPv6: the port, if present, follows the closing bracket.
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            22
        } else {
            after.strip_prefix(':')?.parse().ok()?
        };
        (host.to_string(), port)
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (host_port.to_string(), 22),
        }
    };
    if user.is_empty() || host.is_empty() {
        return None;
    }
    Some((user.to_string(), host, port))
}

/// Check if a command is interactive (would hang the executor waiting for input).
/// These commands take over the terminal and never produce the expected marker.
fn is_interactive_command(cmd: &str) -> bool {
    let first_word = cmd
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches("./");
    // Strip path prefix (e.g. /usr/bin/vim → vim).
    let prog = first_word.rsplit('/').next().unwrap_or(first_word);
    matches!(
        prog,
        "vim"
            | "vi"
            | "nano"
            | "emacs"
            | "pico"
            | "ed"
            | "top"
            | "htop"
            | "btop"
            | "btop++"
            | "glances"
            | "atop"
            | "less"
            | "more"
            | "most"
            | "man"
            | "info"
            | "mc"
            | "midnight"
            | "screen"
            | "tmux"
            | "passwd"
            | "chsh"
            | "chfn"
            | "telnet"
            | "ftp"
            | "sftp"
            | "nc"
            | "ncat"
            | "mysql"
            | "psql"
            | "sqlite3"
            | "redis-cli"
            | "python"
            | "python3"
            | "node"
            | "irb"
            | "pry"
            | "bash"
            | "sh"
            | "zsh"
            | "fish"
            | "dash"
            | "su"
            | "sudo" // sudo can be interactive (e.g. sudo -i)
    )
}

// ---------------------------------------------------------------------------
// SGR mouse encoding for interactive terminal mode
// ---------------------------------------------------------------------------

/// Encode a crossterm mouse event as an SGR mouse sequence.
///
/// Returns `None` for event types that don't have a standard SGR encoding.
///
/// Format: `\x1b[<{button};{x};{y}M` for press/motion, `\x1b[<{button};{x};{y}m`
/// for release.  Coordinates are 1-based.
fn encode_sgr_mouse(m: &crossterm::event::MouseEvent, x: usize, y: usize) -> Option<Vec<u8>> {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

    // Base button code.
    let (button, is_release) = match m.kind {
        MouseEventKind::Down(MouseButton::Left) => (0, false),
        MouseEventKind::Down(MouseButton::Right) => (2, false),
        MouseEventKind::Down(MouseButton::Middle) => (1, false),
        MouseEventKind::Up(MouseButton::Left) => (0, true),
        MouseEventKind::Up(MouseButton::Right) => (2, true),
        MouseEventKind::Up(MouseButton::Middle) => (1, true),
        MouseEventKind::Drag(MouseButton::Left) => (32, false),
        MouseEventKind::Drag(MouseButton::Right) => (34, false),
        MouseEventKind::Drag(MouseButton::Middle) => (33, false),
        MouseEventKind::Moved => (35, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        _ => return None,
    };

    // Add modifier flags.
    let mut code = button;
    if m.modifiers.contains(KeyModifiers::SHIFT) {
        code |= 4;
    }
    if m.modifiers.contains(KeyModifiers::ALT) {
        code |= 8;
    }
    if m.modifiers.contains(KeyModifiers::CONTROL) {
        code |= 16;
    }

    let suffix = if is_release { b'm' } else { b'M' };
    Some(format!("\x1b[<{code};{x};{y}").into_bytes()).map(|mut v| {
        v.push(suffix);
        v
    })
}

/// Encode a crossterm mouse event using the legacy (pre-SGR) encoding.
///
/// Format: `\x1b[M` followed by 3 bytes: `(button_code + 32)`,
/// `(x + 32)`, `(y + 32)`.  Coordinates are 1-based and clamped to 255.
///
/// Returns `None` for event types that don't have a standard encoding.
fn encode_legacy_mouse(m: &crossterm::event::MouseEvent, x: usize, y: usize) -> Option<Vec<u8>> {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

    // Base button code (same as SGR for the low bits).
    let button = match m.kind {
        MouseEventKind::Down(MouseButton::Left) => 0,
        MouseEventKind::Down(MouseButton::Right) => 2,
        MouseEventKind::Down(MouseButton::Middle) => 1,
        MouseEventKind::Up(_) => 3, // Release is button 3 in legacy mode.
        MouseEventKind::Drag(MouseButton::Left) => 32,
        MouseEventKind::Drag(MouseButton::Right) => 34,
        MouseEventKind::Drag(MouseButton::Middle) => 33,
        MouseEventKind::Moved => 35,
        MouseEventKind::ScrollUp => 64,
        MouseEventKind::ScrollDown => 65,
        _ => return None,
    };

    // Add modifier flags.
    let mut code = button;
    if m.modifiers.contains(KeyModifiers::SHIFT) {
        code |= 4;
    }
    if m.modifiers.contains(KeyModifiers::ALT) {
        code |= 8;
    }
    if m.modifiers.contains(KeyModifiers::CONTROL) {
        code |= 16;
    }

    // Clamp coordinates to legacy max (255 - 32 = 223 usable).
    let bx = (code + 32).min(255) as u8;
    let sx = ((x - 1) + 32).min(255) as u8;
    let sy = ((y - 1) + 32).min(255) as u8;

    Some(vec![0x1b, b'[', b'M', bx, sx, sy])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    // ── Canary stage window (#705) ────────────────────────────────────

    fn stage_window(
        app: &mut App,
        hosts: &[&str],
    ) -> tokio::sync::oneshot::Receiver<Option<Vec<String>>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sid = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::StageConfirmationRequest {
            session_id: sid,
            command: "systemctl restart nginx".into(),
            explanation: "Canary write, stage 2 of 2".into(),
            destructive: false,
            hosts: hosts.iter().map(|h| h.to_string()).collect(),
            respond_to: tx,
        });
        rx
    }

    fn press_key(app: &mut App, code: crossterm::event::KeyCode) {
        app.handle_key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::empty(),
        ));
    }

    #[test]
    fn a_stage_window_lists_its_hosts_and_lets_the_user_leave_some_out() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut rx = stage_window(&mut app, &["web-1", "web-3", "web-4"]);
        assert_eq!(app.mode, AppMode::Confirming);
        let p = app.pending_confirm.as_ref().unwrap();
        assert_eq!(p.radius, ["web-1", "web-3", "web-4"], "the stage's own hosts, not the fleet");
        assert!(p.radius_expanded, "the list is shown from the start");
        press_key(&mut app, KeyCode::Down);
        press_key(&mut app, KeyCode::Char(' '));
        let stage = app.pending_confirm.as_ref().unwrap().stage.clone().unwrap();
        assert_eq!(stage.excluded, [false, true, false]);
        assert_eq!(stage.included(), 2);
        press_key(&mut app, KeyCode::Char('y'));
        assert_ne!(app.mode, AppMode::Confirming);
        assert_eq!(rx.try_recv().unwrap(), Some(vec!["web-1".to_string(), "web-4".into()]));
    }

    #[test]
    fn the_stage_picker_wins_over_an_open_side_panel() {
        // #773 review: with the panel open, ↓ + Space still picks the host.
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.side_panel.open = true;
        let mut rx = stage_window(&mut app, &["web-1", "web-2"]);
        press_key(&mut app, KeyCode::Down);
        press_key(&mut app, KeyCode::Char(' '));
        press_key(&mut app, KeyCode::Char('y'));
        assert_eq!(rx.try_recv().unwrap(), Some(vec!["web-1".to_string()]));
    }

    #[test]
    fn approving_a_stage_with_every_host_left_out_is_a_denial() {
        // #773 review: nothing would run, so the agent and the journal
        // both get a no.
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut rx = stage_window(&mut app, &["web-1", "web-2"]);
        press_key(&mut app, KeyCode::Char(' '));
        press_key(&mut app, KeyCode::Down);
        press_key(&mut app, KeyCode::Char(' '));
        press_key(&mut app, KeyCode::Char('y'));
        assert_eq!(rx.try_recv().unwrap(), None);
    }

    #[test]
    fn a_denied_stage_window_answers_none() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut rx = stage_window(&mut app, &["web-2"]);
        press_key(&mut app, crossterm::event::KeyCode::Char('n'));
        assert_eq!(rx.try_recv().unwrap(), None);
    }

    #[test]
    fn a_one_host_stage_has_no_exclusion_keys() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut rx = stage_window(&mut app, &["web-2"]);
        press_key(&mut app, KeyCode::Char(' '));
        assert_eq!(app.pending_confirm.as_ref().unwrap().stage.as_ref().unwrap().included(), 1);
        press_key(&mut app, KeyCode::Char('y'));
        assert_eq!(rx.try_recv().unwrap(), Some(vec!["web-2".to_string()]));
    }

    #[test]
    fn fleet_policy_label_names_the_staged_write() {
        // #705: a canary group writes in two confirmed stages.
        assert_eq!(fleet_policy_label(filar_core::HostGroupPolicy::ReadOnly), "read-only");
        let canary = fleet_policy_label(filar_core::HostGroupPolicy::Canary);
        assert!(canary.starts_with("canary"), "{canary}");
        assert!(canary.contains("each stage confirmed"), "{canary}");
    }

    #[test]
    fn app_new_initializes_correctly() {
        let app = App::new("test-target".into(), CommandConfirmMode::Always);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.messages.len(), 1); // system message
        assert!(!app.agent_running);
        assert!(!app.should_quit);
    }

    #[test]
    fn app_handle_enter_sends_input() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "hello world".into();

        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));

        assert_eq!(app.mode, AppMode::Thinking);
        assert!(app.agent_running);
        assert!(app.input.is_empty());
        assert_eq!(app.take_input(), Some("hello world".to_string()));
        // User message added to history.
        assert!(matches!(
            &app.messages[1],
            ChatBlock::User(s) if s == "hello world"
        ));
    }

    // ── Fleet layer (#432) ──────────────────────────────────────────

    fn fleet_target(name: &str, tags: &[&str]) -> filar_core::SshTarget {
        filar_core::SshTarget {
            name: name.into(),
            host: format!("{name}.example"),
            port: 22,
            user: "ops".into(),
            auth: filar_core::SshAuth::Key {
                path: None,
                passphrase: None,
            },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: tags.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn app_with_groups() -> App {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            fleet_target("web-1", &["web"]),
            fleet_target("web-2", &["web"]),
            fleet_target("db-1", &["db"]),
        ];
        app.host_groups = vec![
            filar_core::HostGroup {
                name: "web".into(),
                match_tags: vec!["web".into()],
                ..Default::default()
            },
            filar_core::HostGroup {
                name: "db".into(),
                match_tags: vec!["db".into()],
                ..Default::default()
            },
        ];
        app
    }

    #[test]
    fn entering_the_fleet_adds_a_layer_and_leaves_the_tabs_alone() {
        let mut app = app_with_groups();
        app.new_tab();
        let tabs_before: Vec<SessionId> = app.sessions.iter().map(|s| s.id).collect();
        let executors_before = app.take_pending_local_executors().len();
        assert!(app.enter_fleet("web"));
        assert!(app.in_fleet());
        let fleet = app.fleet().expect("fleet open");
        assert_eq!(fleet.group_name(), "web");
        let names: Vec<String> = fleet.members().iter().map(|m| m.name()).collect();
        assert_eq!(names, ["web-1", "web-2"]);
        // Ordinary tabs are untouched and the fleet gets no executor.
        let tabs_after: Vec<SessionId> = app
            .tab_indices()
            .iter()
            .map(|&i| app.sessions[i].id)
            .collect();
        assert_eq!(tabs_after, tabs_before);
        assert!(app.take_pending_local_executors().is_empty());
        assert_eq!(executors_before, 1);
    }

    #[test]
    fn a_group_takes_network_devices_by_their_tags() {
        let mut app = app_with_groups();
        let mut sw = filar_core::NetTarget::new("sw-1", "10.0.0.2", filar_core::NetVendor::Iosxe, "netops");
        sw.tags = vec!["web".into()];
        let mut other = filar_core::NetTarget::new("sw-2", "10.0.0.3", filar_core::NetVendor::Junos, "netops");
        other.tags = vec!["core".into()];
        app.net_targets = vec![sw, other];
        assert!(app.enter_fleet("web"));
        let fleet = app.fleet().expect("fleet open");
        let names: Vec<String> = fleet.members().iter().map(|m| m.name()).collect();
        assert_eq!(names, ["web-1", "web-2", "sw-1"]);
        assert!(fleet.members()[2].target().as_net().is_some());
        // Its password is looked up under its own name; none is stored, so
        // the intro says where to put it.
        let intro: Vec<String> = app
            .messages
            .iter()
            .filter_map(|b| match b {
                ChatBlock::System(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert!(intro.iter().any(|l| l.contains("net_target:<device>")), "{intro:?}");
    }

    #[test]
    fn a_configuration_comparison_puts_its_diff_in_the_feed() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let before = app.messages.len();
        let sid = app.sessions[app.active].id;
        let mut view = test_fleet_view();
        view.config_diff = Some("Configuration comparison (show running-config):\n+ ntp server 10.0.0.2".into());
        app.handle_agent_event(TuiEvent::FleetSummary { session_id: sid, view });
        assert_eq!(app.messages.len(), before + 1);
        assert!(matches!(
            app.messages.last(),
            Some(ChatBlock::System(s)) if s.contains("+ ntp server 10.0.0.2")
        ));
    }

    #[test]
    fn a_multi_line_note_is_exported_as_written() {
        let blocks = vec![
            ChatBlock::System("Configuration comparison:\n- vlan 10\n+ vlan 20".into()),
            ChatBlock::System("connected".into()),
        ];
        let md = messages_to_markdown(&blocks, "fleet:core", &None);
        assert!(md.contains("```text\nConfiguration comparison:\n- vlan 10\n+ vlan 20\n```"), "{md}");
        assert!(md.contains("*connected*"), "{md}");
    }

    // ── Fleet summary panel (#438) ──────────────────────────────────

    #[test]
    fn a_fleet_summary_goes_to_the_panel_and_never_to_the_feed() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let before = app.messages.len();
        assert_eq!(
            app.panel_content(),
            crate::side_panel::PanelContent::Operations
        );
        let sid = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::FleetSummary {
            session_id: sid,
            view: test_fleet_view(),
        });
        assert_eq!(
            app.messages.len(),
            before,
            "host output never enters the feed or history"
        );
        assert_eq!(
            app.panel_content(),
            crate::side_panel::PanelContent::FleetSummary
        );
        assert!(app.panel_has_content(), "a wide terminal docks the table");
        // Outside the fleet the panel keeps showing operations.
        app.leave_fleet_view();
        assert_eq!(
            app.panel_content(),
            crate::side_panel::PanelContent::Operations
        );
    }

    #[test]
    fn a_late_summary_of_an_older_operation_does_not_replace_a_newer_one() {
        let older = test_fleet_view();
        let mut newer = test_fleet_view();
        newer.command = "uname -r".into();
        assert!(newer.operation > older.operation, "ids grow");
        let mut app = test_fleet_app(newer);
        let sid = app.sessions[app.active].id;
        // A cancelled run winding down reports after the next one did (#437).
        app.handle_agent_event(TuiEvent::FleetSummary {
            session_id: sid,
            view: older,
        });
        let shown = app.active_session().fleet_view.as_ref().expect("view");
        assert_eq!(shown.command, "uname -r", "the newer summary stays");
    }

    #[test]
    fn page_keys_scroll_the_summary_and_moving_resets_it() {
        let mut app = test_fleet_app(test_fleet_view());
        let key = |c| crossterm::event::KeyEvent::new(c, crossterm::event::KeyModifiers::NONE);
        app.side_panel.open = true;
        app.handle_key(key(crossterm::event::KeyCode::PageDown));
        assert_eq!(app.side_panel.scroll, 5);
        app.handle_key(key(crossterm::event::KeyCode::PageUp));
        app.handle_key(key(crossterm::event::KeyCode::PageUp));
        assert_eq!(app.side_panel.scroll, 0);
        app.handle_key(key(crossterm::event::KeyCode::PageDown));
        app.handle_key(key(crossterm::event::KeyCode::Down));
        assert_eq!(
            app.side_panel.scroll, 0,
            "a new selection starts at its own row"
        );
    }

    #[test]
    fn enter_in_the_open_panel_expands_the_selected_group() {
        let mut app = test_fleet_app(test_fleet_view());
        let key = |c| crossterm::event::KeyEvent::new(c, crossterm::event::KeyModifiers::NONE);
        app.side_panel.open = true;
        app.handle_key(key(crossterm::event::KeyCode::Down));
        assert_eq!(app.side_panel.selected, 1);
        app.handle_key(key(crossterm::event::KeyCode::Enter));
        assert!(
            app.side_panel.expanded.contains(&1),
            "Enter expands the second group"
        );
        app.handle_key(key(crossterm::event::KeyCode::Enter));
        assert!(
            !app.side_panel.expanded.contains(&1),
            "and collapses it again"
        );
        // A dropped host has nothing to expand.
        app.handle_key(key(crossterm::event::KeyCode::Down));
        app.handle_key(key(crossterm::event::KeyCode::Enter));
        assert!(app.side_panel.expanded.is_empty());
    }

    #[test]
    fn a_fleet_command_block_shows_one_line_in_the_feed() {
        let mut app = test_fleet_app(test_fleet_view());
        app.push_message(ChatBlock::Command {
            command: "uname -r".into(),
            explanation: String::new(),
            output: Some(
                "operation #3: 3 of 3 hosts answered\noperation #3 · ad-hoc\nsame on 3".into(),
            ),
            approved: true,
            tool: None,
        });
        let idx = app.messages.len() - 1;
        assert!(
            app.collapsed_set().contains(&idx),
            "collapsed to its headline in the fleet"
        );
    }

    // ── Fleet cancellation (#437) ───────────────────────────────────

    #[test]
    fn ctrl_z_in_the_fleet_cancels_the_operation_and_keeps_its_partial_answers() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let token = tokio_util::sync::CancellationToken::new();
        app.cancellation = Some(token.clone());
        app.agent_running = true;
        app.mode = AppMode::Thinking;
        // The approved command, still waiting for its output.
        app.push_message(ChatBlock::Command {
            command: "uname -r".into(),
            explanation: String::new(),
            output: None,
            approved: true,
            tool: None,
        });

        app.handle_key(ctrl_key('z'));
        assert!(token.is_cancelled(), "the fleet run is told to stop");
        assert_eq!(app.mode, AppMode::Normal);
        assert!(
            matches!(app.messages.last(), Some(ChatBlock::System(s)) if s.contains("running ones get Ctrl-C"))
        );

        // The partial summary arrives after the cancellation and fills the
        // command block that was waiting for it, not a second one.
        let sid = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id: sid,
            event: filar_agent::AgentEvent::CommandFinished {
                proposal_id: None,
                command: "uname -r".into(),
                output: "operation #7: 1 of 2 hosts answered, 0 did not answer — 1 ok, 1 cancelled"
                    .into(),
                denied: false,
                exit_code: None,
                duration_ms: None,
            },
        });
        let commands: Vec<_> = app
            .messages
            .iter()
            .filter_map(|b| match b {
                ChatBlock::Command { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(commands.len(), 1, "one block for one command");
        assert!(commands[0]
            .as_deref()
            .is_some_and(|o| o.contains("1 cancelled")));
    }

    // ── Fleet credentials (#436) ────────────────────────────────────

    /// `web-1` by key, `web-2` and `web-3` by password; only `web-3` has a
    /// password in the credential store.
    fn app_with_password_hosts() -> App {
        let mut app = app_with_groups();
        let password = |name: &str| filar_core::SshTarget {
            auth: filar_core::SshAuth::Password { password: None },
            ..fleet_target(name, &["web"])
        };
        app.ssh_targets = vec![
            fleet_target("web-1", &["web"]),
            password("web-2"),
            password("web-3"),
        ];
        let store = StaticSecretProvider::new();
        store.insert("ssh_target:web-3", "hunter2-of-web-3");
        // A shared password is not a fleet credential.
        store.insert("SSH_PASSWORD", "hunter2-shared");
        app.credential_store = Arc::new(store);
        app
    }

    fn feed_text(app: &App) -> String {
        app.messages
            .iter()
            .map(|b| match b {
                ChatBlock::System(s) | ChatBlock::User(s) => s.clone(),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_host_without_credentials_drops_out_and_is_named_at_entry() {
        let mut app = app_with_password_hosts();
        assert!(app.enter_fleet("web"));
        assert_eq!(app.fleet_radius(), ["web-1", "web-3"], "web-2 is not asked");
        let feed = feed_text(&app);
        assert!(feed.contains("Hosts: web-1, web-3"), "{feed}");
        assert!(feed.contains("Skipped, no credentials: web-2"), "{feed}");
        assert!(feed.contains("ssh_target:<host>"), "{feed}");
        // The composition itself is unchanged: web-2 is still a member, so
        // every summary names it as skipped.
        assert_eq!(app.fleet().expect("fleet").len(), 3);
    }

    #[test]
    fn no_secret_reaches_the_fleet_transcript() {
        let mut app = app_with_password_hosts();
        app.enter_fleet("web");
        let feed = feed_text(&app);
        assert!(!feed.contains("hunter2"), "{feed}");
        assert!(!messages_to_markdown(&app.messages, "fleet:web", &None).contains("hunter2"));
    }

    #[test]
    fn ctrl_p_in_the_fleet_takes_no_group_wide_secret() {
        let mut app = app_with_password_hosts();
        app.enter_fleet("web");
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('p'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        assert_eq!(
            app.mode,
            AppMode::Normal,
            "no masked prompt for the whole group"
        );
        assert!(filar_core::SecretProvider::secret_names(&*app.secrets).is_empty());
        assert!(feed_text(&app).contains("Passwords are per host"));
    }

    #[test]
    fn ctrl_w_leaves_the_fleet_back_to_the_tab_it_was_entered_from() {
        let mut app = app_with_groups();
        app.new_tab();
        app.switch_to_tab(1);
        let origin = app.sessions[app.active].id;
        app.enter_fleet("web");
        app.handle_key(ctrl_key('w'));
        assert!(app.fleet().is_none(), "fleet closed");
        assert!(!app.should_quit, "closing the fleet never quits");
        assert_eq!(app.sessions[app.active].id, origin);
        assert_eq!(app.sessions.len(), 2);
    }

    #[test]
    fn ctrl_n_in_the_fleet_opens_an_ordinary_tab_not_a_second_fleet() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.handle_key(ctrl_key('n'));
        assert!(!app.in_fleet(), "the new tab is on screen");
        assert!(app.sessions[app.active].fleet.is_none());
        assert_eq!(app.tab_indices().len(), 2);
        assert_eq!(
            app.sessions.iter().filter(|s| s.fleet.is_some()).count(),
            1,
            "the fleet stays open in the background, and stays one"
        );
        assert_eq!(
            app.take_pending_local_executors().len(),
            1,
            "an ordinary local tab"
        );
        assert_eq!(app.sessions[app.active].target_name, "local-2");
    }

    #[test]
    fn tab_navigation_leaves_the_fleet_and_re_entering_resumes_it() {
        let mut app = app_with_groups();
        app.new_tab();
        let origin = app.sessions[app.active].id;
        app.enter_fleet("web");
        let op_id = app.fleet().map(|f| f.id());
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::CONTROL,
        ));
        assert!(!app.in_fleet());
        assert_eq!(app.sessions[app.active].id, origin);
        assert!(app.fleet().is_some(), "left, not closed");
        // Retagging after entry does not change the open fleet (#426).
        app.ssh_targets.push(fleet_target("web-3", &["web"]));
        assert!(app.enter_fleet("web"));
        assert_eq!(app.fleet().map(|f| f.id()), op_id, "resumed, not reopened");
        assert_eq!(app.fleet().map(|f| f.len()), Some(2));
    }

    #[test]
    fn another_group_replaces_the_open_fleet() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.enter_fleet("db");
        assert_eq!(app.sessions.iter().filter(|s| s.fleet.is_some()).count(), 1);
        assert_eq!(app.fleet().map(|f| f.group_name()), Some("db"));
        app.exit_fleet();
        assert_eq!(app.sessions.len(), 1);
        assert!(!app.in_fleet());
    }

    #[test]
    fn tab_numbers_count_ordinary_tabs_only() {
        let mut app = app_with_groups();
        app.new_tab();
        app.enter_fleet("web");
        app.switch_to_tab(2);
        assert_eq!(app.sessions[app.active].target_name, "local-2");
        app.switch_to_tab(1);
        assert_eq!(app.sessions[app.active].target_name, "local");
        // Walking the tabs never lands on the fleet.
        for _ in 0..4 {
            app.next_tab();
            assert!(!app.in_fleet());
        }
    }

    #[test]
    fn in_the_fleet_only_the_agent_reaches_hosts() {
        use crossterm::event::KeyCode;
        let mut app = app_with_groups();
        app.enter_fleet("web");
        // A prompt goes to the fleet agent (#435), whose every command
        // passes the fleet gate.
        for c in "uptime".chars() {
            app.handle_key(key_event(KeyCode::Char(c)));
        }
        app.handle_key(key_event(KeyCode::Enter));
        assert_eq!(
            app.take_input().as_deref(),
            Some("uptime"),
            "sent to the fleet agent"
        );
        app.mode = AppMode::Normal;
        app.agent_running = false;
        // Everything that would reach a host around the agent is refused.
        app.input.clear();
        app.cursor_pos = 0;
        app.handle_key(key_event(KeyCode::Char('!')));
        for c in "ls".chars() {
            app.handle_key(key_event(KeyCode::Char(c)));
        }
        app.handle_key(key_event(KeyCode::Enter));
        assert_eq!(app.take_input(), None, "no shell escape");
        app.handle_key(ctrl_key('t'));
        assert!(!app.take_toggle_interactive(), "no interactive terminal");
        app.handle_key(ctrl_key('p'));
        assert_eq!(app.mode, AppMode::Normal, "no password input");
        app.input.clear();
        app.cursor_pos = 0;
        app.handle_key(key_event(KeyCode::Char('/')));
        assert!(app.pending_path_picker.is_none(), "no path picker");
        assert_eq!(app.input, "/");
        app.handle_key(key_event(KeyCode::F(3)));
        assert!(
            !app.session_select_visible,
            "no session restore into the fleet"
        );
    }

    /// #753: the agent's "stopped" line lands in the feed as a system line,
    /// and the summary that follows starts a new answer block.
    #[test]
    fn a_loop_stop_is_one_system_line_before_the_summary() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let session_id = app.sessions[app.active].id;
        app.mode = AppMode::Thinking;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::LoopStopped(filar_agent::LoopStop::Repeating {
                command: "cp a.bak a".into(),
                times: 3,
            }),
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::TextDelta("I kept restoring the backup.".into()),
        });
        let n = app.messages.len();
        assert!(
            matches!(&app.messages[n - 2], ChatBlock::System(t) if t.contains("proposed 3 times (cp a.bak a)")),
            "{:?}",
            app.messages
        );
        assert!(matches!(&app.messages[n - 1], ChatBlock::Agent(t) if t == "I kept restoring the backup."));
    }

    #[test]
    fn the_loop_stop_line_masks_a_registered_value() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.secrets.insert("$FILAR_CHAT_PASSWORD_1", "Abc(**^");
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::LoopStopped(filar_agent::LoopStop::Repeating {
                command: "echo Abc(**^ | sudo -S true".into(),
                times: 3,
            }),
        });
        let line = match app.messages.last() {
            Some(ChatBlock::System(t)) => t.clone(),
            other => panic!("{other:?}"),
        };
        assert!(!line.contains("Abc(**^"), "{line}");
        assert!(line.contains("‹secret FILAR_CHAT_PASSWORD_1›"), "{line}");
    }

    // --- #752: a password typed in the chat ---------------------------------

    fn type_and_enter(app: &mut App, text: &str) {
        app.input = text.to_string();
        app.cursor_pos = text.chars().count();
        app.handle_key(key_event(KeyCode::Enter));
    }

    #[test]
    fn a_password_in_the_chat_holds_the_message_back() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "пароль Abc(**^ подставь в файл");
        assert!(app.pending_chat_password.is_some(), "the window opens");
        assert!(app.pending_input.is_none(), "nothing is sent yet");
        assert!(!app.agent_running);
        assert!(app.input_history.is_empty(), "the value is not in the history yet");
        assert_eq!(app.input, "пароль Abc(**^ подставь в файл", "the input stays");
    }

    #[test]
    fn y_turns_the_chat_password_into_a_secret_before_sending() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "пароль Abc(**^ подставь в файл");
        app.handle_key(key_event(KeyCode::Char('y')));
        assert!(app.pending_chat_password.is_none());
        let sent = app.pending_input.clone().expect("the message is sent");
        assert_eq!(sent, "пароль $FILAR_SECRET_1 подставь в файл");
        assert!(!sent.contains("Abc(**^"), "the model never sees the value");
        assert_eq!(
            filar_core::SecretProvider::get(app.secrets.as_ref(), "$FILAR_SECRET_1").expect("secret stored"),
            "Abc(**^"
        );
        assert_eq!(app.input_history, vec![sent.clone()]);
        let shown = app
            .messages
            .iter()
            .any(|m| matches!(m, ChatBlock::User(t) | ChatBlock::System(t) if t.contains("Abc(**^")));
        assert!(!shown, "the value is not in the feed");
        assert!(app.chat_passwords.is_empty());
        assert!(app.input.is_empty());
    }

    #[test]
    fn russian_layout_y_converts_too() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "password: hunter2!");
        app.handle_key(key_event(KeyCode::Char('н')));
        assert_eq!(app.pending_input.as_deref(), Some("password: $FILAR_SECRET_1"));
    }

    #[test]
    fn n_sends_as_typed_and_flags_the_value_in_the_confirmation() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "пароль Abc(**^ подставь в файл");
        app.handle_key(key_event(KeyCode::Char('n')));
        assert_eq!(
            app.pending_input.as_deref(),
            Some("пароль Abc(**^ подставь в файл"),
            "sent as typed"
        );
        assert_eq!(
            app.chat_passwords,
            vec![("$FILAR_CHAT_PASSWORD_1".to_string(), "Abc(**^".to_string())]
        );
        // A masking slot: exports, the audit and command output hide it.
        assert_eq!(
            filar_core::SecretProvider::get(app.secrets.as_ref(), "$FILAR_CHAT_PASSWORD_1").expect("slot"),
            "Abc(**^"
        );
        assert!(
            !filar_core::redact_secrets("cmd Abc(**^", app.secrets.as_ref()).contains("Abc(**^"),
            "export/audit redaction masks the chat password"
        );

        app.mode = AppMode::Thinking;
        let _rx = request_confirmation(&mut app, "sed -i 's/old/Abc(**^/' /opt/app.conf", "replace");
        let pending = app.pending_confirm.as_ref().expect("dialog");
        assert!(pending.chat_password, "the dialog is flagged");
        let shown = app.mask_chat_passwords(&pending.command);
        assert!(!shown.contains("Abc(**^"), "{shown}");
        assert!(shown.contains("‹secret FILAR_CHAT_PASSWORD_1›"), "{shown}");
    }

    #[test]
    fn a_command_without_the_chat_password_is_not_flagged() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "пароль Abc(**^ подставь в файл");
        app.handle_key(key_event(KeyCode::Char('n')));
        app.mode = AppMode::Thinking;
        let _rx = request_confirmation(&mut app, "ls /opt", "list");
        assert!(!app.pending_confirm.as_ref().expect("dialog").chat_password);
    }

    #[test]
    fn esc_returns_to_editing_without_sending() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "пароль Abc(**^");
        app.handle_key(key_event(KeyCode::Esc));
        assert!(app.pending_chat_password.is_none());
        assert!(app.pending_input.is_none());
        assert_eq!(app.input, "пароль Abc(**^");
        assert_eq!(app.mode, AppMode::Normal);
        assert!(filar_core::SecretProvider::get(app.secrets.as_ref(), "$FILAR_SECRET_1").is_err());
    }

    #[test]
    fn ordinary_messages_and_shell_escapes_are_not_intercepted() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        type_and_enter(&mut app, "поменял пароль вчера, проверь логи");
        assert!(app.pending_chat_password.is_none());
        assert!(app.pending_input.is_some(), "sent at once");
    }

    /// Deliver a confirmation request for `command` to the active session.
    fn request_confirmation(
        app: &mut App,
        command: &str,
        explanation: &str,
    ) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandProposed {
                proposal_id: 1,
                command: command.into(),
                explanation: explanation.into(),
                destructive: false,
                tool: filar_core::ToolInvocation {
                    name: "run_command".into(),
                    arguments: serde_json::json!({ "command": command }),
                },
                confirm_mode: filar_core::CommandConfirmMode::Always,
            },
        });
        app.handle_agent_event(TuiEvent::ConfirmationRequest {
            session_id,
            command: command.into(),
            explanation: explanation.into(),
            destructive: false,
            respond_to: tx,
        });
        rx
    }

    /// The command block keeps the tool call behind it — confirmed or
    /// auto-approved — so the history can replay it as one (#525).
    #[test]
    fn command_blocks_keep_the_tool_call() {
        use crossterm::event::KeyCode;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let mut rx = request_confirmation(&mut app, "uptime", "load average");
        app.handle_key(key_event(KeyCode::Char('a')));
        assert_eq!(rx.try_recv(), Ok(true));
        let Some(ChatBlock::Command {
            tool: Some(tool), ..
        }) = app.messages.last()
        else {
            panic!("confirmed block without a tool: {:?}", app.messages.last());
        };
        assert_eq!(tool.name, "run_command");
        assert_eq!(tool.arguments["command"], "uptime");

        // Auto-approved: no confirmation, the block comes from the result.
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandProposed {
                proposal_id: 2,
                command: "cat /etc/hosts".into(),
                explanation: "Read file: /etc/hosts".into(),
                destructive: false,
                tool: filar_core::ToolInvocation {
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "path": "/etc/hosts" }),
                },
                confirm_mode: filar_core::CommandConfirmMode::Always,
            },
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandFinished {
                proposal_id: None,
                command: "cat /etc/hosts".into(),
                output: "127.0.0.1 localhost".into(),
                denied: false,
                exit_code: None,
                duration_ms: None,
            },
        });
        let Some(ChatBlock::Command {
            tool: Some(tool),
            output: Some(out),
            ..
        }) = app.messages.last()
        else {
            panic!(
                "auto-approved block without a tool: {:?}",
                app.messages.last()
            );
        };
        assert_eq!(tool.name, "read_file");
        assert_eq!(out, "127.0.0.1 localhost");
    }

    #[test]
    fn the_fleet_gate_shows_the_radius_and_one_approval_answers_it() {
        use crossterm::event::KeyCode;
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let mut rx = request_confirmation(&mut app, "uname -r", "kernel version");
        assert_eq!(app.mode, AppMode::Confirming);
        let pending = app.pending_confirm.as_ref().expect("gate open");
        assert_eq!(
            pending.radius,
            ["web-1", "web-2"],
            "the radius is the fleet's frozen composition"
        );
        assert!(
            !pending.radius_expanded,
            "a counter first, the list on demand"
        );
        assert_eq!(
            pending.explanation, "kernel version",
            "only F2 rewrites the explanation"
        );

        app.handle_key(key_event(KeyCode::Char('l')));
        assert!(app
            .pending_confirm
            .as_ref()
            .is_some_and(|p| p.radius_expanded));
        app.handle_key(key_event(KeyCode::Char('д')));
        assert!(
            app.pending_confirm
                .as_ref()
                .is_some_and(|p| !p.radius_expanded),
            "l toggles back"
        );
        assert_eq!(
            app.mode,
            AppMode::Confirming,
            "expanding never answers the gate"
        );

        app.handle_key(key_event(KeyCode::Char('a')));
        assert_eq!(rx.try_recv(), Ok(true), "one approval for both hosts");
        assert!(app.pending_confirm.is_none());
    }

    #[test]
    fn f2_in_the_fleet_names_the_radius_in_the_explanation() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.toggle_explain_mode();
        let _rx = request_confirmation(&mut app, "uptime", "load average");
        let pending = app.pending_confirm.as_ref().expect("gate open");
        assert_eq!(
            pending.explanation,
            "load average (runs on 2 hosts: web-1, web-2)"
        );
        // The feed (and so the Explain transcript) keeps the same text.
        assert_eq!(
            app.pending_proposal.as_ref().map(|(_, e, _)| e.as_str()),
            Some("load average (runs on 2 hosts: web-1, web-2)")
        );
    }

    #[test]
    fn a_write_refused_by_the_fleet_gate_reads_as_a_denial_with_its_reason() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandFinished {
                proposal_id: None,
                command: "systemctl restart nginx".into(),
                output: filar_agent::fleet_gate::FLEET_WRITE_DENIED.into(),
                denied: true,
                exit_code: None,
                duration_ms: None,
            },
        });
        match app.messages.last() {
            Some(ChatBlock::System(line)) => assert_eq!(
                line,
                "Denied: systemctl restart nginx — the fleet is read-only, nothing was sent to any host"
            ),
            other => panic!("expected a denial line, got {other:?}"),
        }
    }

    #[test]
    fn closing_the_fleet_releases_its_session_and_reentry_is_a_new_one() {
        // The runner drops the fleet's executor (and its host connections)
        // on the ids in `closed_ids`; re-entering must never reuse the id.
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let first = app.sessions[app.active].id;
        app.take_closed_ids();
        app.exit_fleet();
        assert_eq!(
            app.take_closed_ids(),
            vec![first],
            "closing the fleet releases its id"
        );
        app.enter_fleet("web");
        assert_ne!(
            app.sessions[app.active].id, first,
            "re-entry is a new fleet session"
        );
    }

    #[test]
    fn a_single_host_gate_has_no_radius() {
        use crossterm::event::KeyCode;
        let mut app = app_with_groups();
        app.toggle_explain_mode();
        let _rx = request_confirmation(&mut app, "uptime", "load average");
        let pending = app.pending_confirm.as_ref().expect("gate open");
        assert!(pending.radius.is_empty());
        assert_eq!(pending.explanation, "load average");
        app.handle_key(key_event(KeyCode::Char('l')));
        assert!(app
            .pending_confirm
            .as_ref()
            .is_some_and(|p| !p.radius_expanded));
    }

    #[test]
    fn every_single_host_feature_explains_itself_in_the_fleet() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = app_with_groups();
        app.enter_fleet("web");
        let last = |app: &App| match app.messages.last() {
            Some(ChatBlock::System(m)) => m.clone(),
            other => panic!("expected a system block, got {other:?}"),
        };
        app.handle_key(ctrl_key('t'));
        assert_eq!(last(&app), FleetRefusal::Terminal.explanation());
        app.handle_key(ctrl_key('p'));
        assert_eq!(last(&app), FleetRefusal::Password.explanation());
        app.handle_key(KeyEvent::new(
            KeyCode::Char('F'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(last(&app), FleetRefusal::PathPicker.explanation());
        app.handle_key(key_event(KeyCode::F(3)));
        assert_eq!(last(&app), FleetRefusal::SessionRestore.explanation());
        for c in "!ls".chars() {
            app.handle_key(key_event(KeyCode::Char(c)));
        }
        app.handle_key(key_event(KeyCode::Enter));
        assert_eq!(last(&app), FleetRefusal::ShellEscape.explanation());
        assert_eq!(app.take_input(), None);
    }

    #[test]
    fn refusals_fit_eighty_columns_and_name_the_way_out() {
        for r in [
            FleetRefusal::Terminal,
            FleetRefusal::ShellEscape,
            FleetRefusal::Password,
            FleetRefusal::PathPicker,
            FleetRefusal::SessionRestore,
        ] {
            let text = r.explanation();
            // A system block is one line, indented by four columns.
            assert!(text.chars().count() <= 76, "{text:?}");
            assert!(text.contains("Ctrl+O") || text.contains("F3"), "{text:?}");
        }
    }

    #[test]
    fn the_fleet_has_no_working_directory_to_sync() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        // OSC 7 cwd sync needs one terminal on one host; the fleet has none.
        assert!(app.cwd.is_none());
        assert!(app.terminal.is_none());
    }

    #[test]
    fn ctrl_o_lists_groups_and_a_group_row_enters_the_fleet() {
        let mut app = app_with_groups();
        app.open_host_select();
        let rows = app.host_select_rows();
        assert!(rows.contains(&HostSelectRow::GroupsHeader { count: 2 }));
        let web = rows
            .iter()
            .find_map(|r| match r {
                HostSelectRow::Group {
                    group: 0,
                    selection,
                } => Some(*selection),
                _ => None,
            })
            .expect("web group row");
        assert_eq!(web, 1 + app.ssh_targets.len(), "after every target");
        app.host_select_index = web;
        app.select_host();
        assert!(app.in_fleet());
        assert!(!app.ctrl_o_needs_connect, "a group never reconnects a tab");
        // The overlay reopened in the fleet starts on the fleet's group.
        app.open_host_select();
        assert_eq!(app.host_select_index, web);
    }

    #[test]
    fn a_filtered_overlay_still_enters_the_group_it_shows() {
        let mut app = app_with_groups();
        app.open_host_select();
        app.host_select_query = "db".into(); // hides `web`, keeps `db`
        app.host_select_ensure_visible();
        let rows = app.host_select_rows();
        let shown: Vec<usize> = rows
            .iter()
            .filter_map(|r| match r {
                HostSelectRow::Group { group, .. } => Some(*group),
                _ => None,
            })
            .collect();
        assert_eq!(shown, [1], "only the db group is visible");
        let sel = rows
            .iter()
            .find_map(|r| match r {
                HostSelectRow::Group { selection, .. } => Some(*selection),
                _ => None,
            })
            .expect("db row");
        app.host_select_index = sel;
        app.select_host();
        assert_eq!(app.fleet().map(|f| f.group_name()), Some("db"));
    }

    fn fleet_host_selection(app: &App, name: &str) -> usize {
        1 + app
            .ssh_targets
            .iter()
            .position(|t| t.name == name)
            .expect("target")
    }

    #[test]
    fn ctrl_o_in_the_fleet_drills_into_a_host_as_a_new_tab() {
        let mut app = app_with_groups();
        let origin = app.sessions[app.active].id;
        app.enter_fleet("web");
        app.take_pending_local_executors();
        app.open_host_select();
        app.host_select_index = fleet_host_selection(&app, "web-2");
        app.select_host();
        // A new ordinary tab, on screen, pointed at the host.
        assert!(!app.in_fleet());
        let tab = app.sessions[app.active].id;
        assert_ne!(tab, origin);
        assert_eq!(app.sessions[app.active].target_name, "~web-2");
        assert!(app.ctrl_o_needs_connect);
        assert_eq!(
            app.take_pending_local_executors(),
            vec![tab],
            "its own executor"
        );
        // The fleet stays open, and the origin tab is untouched.
        assert!(app.fleet().is_some());
        let origin_idx = app.find_session_idx(origin).expect("origin tab");
        assert_eq!(app.sessions[origin_idx].target_name, "local");
        assert_eq!(app.tab_indices().len(), 2);
    }

    #[test]
    fn the_same_host_in_two_places_gets_two_executors_and_the_fleet_none() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.take_pending_local_executors();
        let fleet_id = app.sessions[app.fleet_index().expect("fleet")].id;
        let mut tabs = Vec::new();
        for _ in 0..2 {
            // Back to the fleet, then drill into web-1 again.
            app.enter_fleet("web");
            app.open_host_select();
            app.host_select_index = fleet_host_selection(&app, "web-1");
            app.select_host();
            tabs.push(app.sessions[app.active].id);
        }
        let pending = app.take_pending_local_executors();
        assert_eq!(pending, tabs, "each tab asks for an executor of its own");
        assert_ne!(tabs[0], tabs[1]);
        assert!(!pending.contains(&fleet_id), "the fleet never asks for one");
        // Membership is not exclusive (#426): web-1 is still in the fleet.
        assert!(app.fleet().is_some_and(|f| f.contains("web-1")));
    }

    #[test]
    fn a_tab_mid_switch_runs_nothing_until_the_transport_swaps() {
        use crossterm::event::KeyCode;
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.open_host_select();
        app.host_select_index = fleet_host_selection(&app, "web-2");
        app.select_host(); // drill-in: a fresh local tab labelled ~web-2
        let tab = app.sessions[app.active].id;
        assert_eq!(app.connecting.as_deref(), Some("local-2"));
        for c in "uptime".chars() {
            app.handle_key(key_event(KeyCode::Char(c)));
        }
        app.handle_key(key_event(KeyCode::Enter));
        assert_eq!(app.take_input(), None, "nothing runs on the local executor");
        assert_eq!(app.input, "uptime");
        app.handle_key(ctrl_key('t'));
        assert!(
            !app.take_toggle_interactive(),
            "no terminal on the old executor"
        );
        // The swap lands: sending works again, the label stays.
        app.connect_settled(tab, true);
        assert!(app.connecting.is_none());
        assert_eq!(app.target_name, "~web-2");
        app.handle_key(key_event(KeyCode::Enter));
        assert_eq!(app.take_input().as_deref(), Some("uptime"));
    }

    #[test]
    fn a_failed_switch_gives_the_tab_back_its_real_label() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.open_host_select();
        app.host_select_index = fleet_host_selection(&app, "web-1");
        app.select_host();
        let tab = app.sessions[app.active].id;
        app.connect_settled(tab, false); // TransportSwapFailed
        assert!(app.connecting.is_none());
        assert_eq!(
            app.target_name, "local-2",
            "the tab runs locally and says so"
        );
    }

    #[test]
    fn a_new_switch_abandons_the_one_in_flight() {
        let mut app = app_with_groups();
        app.open_host_select();
        app.host_select_index = fleet_host_selection(&app, "db-1");
        app.select_host(); // tab 1 → db-1, in flight
        let first = app.sessions[app.active].id;
        app.new_tab();
        app.open_host_select();
        app.host_select_index = fleet_host_selection(&app, "web-1");
        app.select_host(); // aborts the first connect
        let idx = app.find_session_idx(first).expect("first tab");
        assert!(app.sessions[idx].connecting.is_none(), "never left blocked");
        assert_eq!(app.sessions[idx].target_name, "local");
        assert!(
            app.connecting.is_some(),
            "the new switch is the one in flight"
        );
    }

    #[test]
    fn cancelling_the_password_settles_the_switch() {
        use crossterm::event::KeyCode;
        let mut app = app_with_groups();
        app.open_host_select();
        app.host_select_index = fleet_host_selection(&app, "db-1");
        app.select_host();
        let tab = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::PasswordNeeded {
            session_id: tab,
            target: app.ssh_targets[2].clone(),
        });
        assert_eq!(app.mode, AppMode::PasswordInput);
        app.handle_key(key_event(KeyCode::Esc));
        assert!(app.connecting.is_none());
        assert_eq!(app.target_name, "local");
    }

    #[test]
    fn the_fleet_overlay_offers_only_the_fleet_s_hosts() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.open_host_select();
        let rows = app.host_select_rows();
        assert!(
            !rows.contains(&HostSelectRow::Local),
            "no local in the fleet overlay"
        );
        let targets: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                HostSelectRow::Target(i) => Some(app.ssh_targets[*i].name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(targets, ["web-1", "web-2"], "db-1 is not in the fleet");
        // Outside the fleet the overlay is unchanged.
        app.leave_fleet_view();
        let rows = app.host_select_rows();
        assert!(rows.contains(&HostSelectRow::Local));
        assert!(rows.contains(&HostSelectRow::Target(2)));
    }

    #[test]
    fn a_restore_overlay_left_open_never_restores_into_the_fleet() {
        let mut app = app_with_groups();
        app.session_select_visible = true; // F3 on the tab
        app.session_select_metas = vec![];
        app.enter_fleet("web"); // then Ctrl+O on a group
        assert!(!app.session_select_visible, "entering the fleet closes it");
        // Even if it were still up, the restore itself refuses.
        app.session_select_visible = true;
        app.select_session();
        assert!(app.in_fleet());
        assert!(app.ssh_info.is_none() && !app.ctrl_o_needs_connect);
        assert!(
            matches!(app.messages.last(), Some(ChatBlock::System(m)) if m == FleetRefusal::SessionRestore.explanation())
        );
    }

    #[test]
    fn a_lone_interactive_tab_keeps_its_keys_with_a_fleet_open() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.leave_fleet_view();
        app.mode = AppMode::Interactive;
        app.terminal = Some(TerminalModel::new(80, 24));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL));
        assert!(!app.in_fleet());
        assert!(
            app.take_term_input().is_some(),
            "Ctrl+Tab goes to the PTY, as with one tab"
        );
    }

    #[test]
    fn the_last_tab_still_quits_with_a_fleet_open() {
        let mut app = app_with_groups();
        app.enter_fleet("web");
        app.handle_key(ctrl_key('w')); // closes the fleet
        assert!(!app.should_quit);
        app.handle_key(ctrl_key('w')); // the only tab
        assert!(app.should_quit);
    }

    #[test]
    fn an_unknown_group_changes_nothing() {
        let mut app = app_with_groups();
        assert!(!app.enter_fleet("nope"));
        assert!(app.fleet().is_none());
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(m)) if m.contains("nope")));
    }

    #[test]
    fn an_empty_group_opens_an_empty_fleet_and_says_so() {
        let mut app = app_with_groups();
        app.host_groups.push(filar_core::HostGroup {
            name: "none".into(),
            match_tags: vec!["absent".into()],
            ..Default::default()
        });
        assert!(app.enter_fleet("none"));
        assert_eq!(app.fleet().map(|f| f.len()), Some(0));
        assert!(app
            .messages
            .iter()
            .any(|b| matches!(b, ChatBlock::System(m) if m.contains("matches no hosts"))));
    }

    // ── Side panel (#431) ───────────────────────────────────────────

    fn job(
        id: &str,
        state: filar_agent::background::JobState,
    ) -> filar_agent::background::JobSnapshot {
        static STARTED: std::sync::OnceLock<filar_agent::background::JobTimes> =
            std::sync::OnceLock::new();
        filar_agent::background::JobSnapshot {
            job_id: id.into(),
            command: format!("run {id}"),
            explanation: String::new(),
            // The same job started once, however often it is looked at.
            times: *STARTED.get_or_init(filar_agent::background::JobTimes::starting_now),
            state,
            output_tail: String::new(),
            remote: false,
            output_settled: true,
        }
    }

    #[test]
    fn operations_come_from_every_tab_in_tab_order() {
        use filar_agent::background::JobState;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.new_tab();
        app.sessions[1].ssh_info = Some("root@web-01:22".into());
        let second = app.sessions[1].id;
        let changed = app.refresh_operations_with(|sid| {
            if sid == second {
                vec![job("job-1", JobState::Running)]
            } else {
                vec![job("job-1", JobState::Done { exit_code: 0 })]
            }
        });
        assert!(changed);
        assert_eq!(app.operations.len(), 2);
        assert_eq!(app.operations[0].hosts[0].name, "local");
        assert_eq!(app.operations[1].hosts[0].name, "root@web-01");
        assert!(app.operations_need_refresh());
        // Switching tabs does not lose the job: the list spans all tabs.
        app.switch_to_tab(0);
        assert_eq!(app.operation_counts().running, 1);
        // Same data again: no redraw needed.
        assert!(!app.refresh_operations_with(|sid| {
            if sid == second {
                vec![job("job-1", JobState::Running)]
            } else {
                vec![job("job-1", JobState::Done { exit_code: 0 })]
            }
        }));
    }

    #[test]
    fn refresh_clamps_the_panel_selection() {
        use filar_agent::background::JobState;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.refresh_operations_with(|_| {
            vec![
                job("job-1", JobState::Running),
                job("job-2", JobState::Running),
            ]
        });
        app.side_panel.selected = 3;
        app.refresh_operations_with(|_| vec![job("job-1", JobState::Cancelled)]);
        assert_eq!(app.side_panel.selected, 1);
        assert!(!app.operations_need_refresh());
    }

    #[test]
    fn selection_follows_the_job_when_rows_are_inserted_above_it() {
        use filar_agent::background::JobState;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.new_tab();
        let first = app.sessions[0].id;
        app.refresh_operations_with(|sid| {
            if sid == first {
                vec![]
            } else {
                vec![job("job-1", JobState::Running)]
            }
        });
        app.side_panel.selected = 1; // host row of the second tab's job-1
                                     // A job starts in the first tab too: two rows appear above the selection.
        app.refresh_operations_with(|_| vec![job("job-1", JobState::Running)]);
        assert_eq!(app.side_panel.selected, 3);
        let rows = crate::side_panel::tree_rows(&app.operations);
        let (op, _) = rows[app.side_panel.selected].target();
        assert_ne!(
            app.operations[op].session, first,
            "still the second tab's job"
        );
    }

    #[test]
    fn a_finished_job_is_refreshed_until_its_output_is_drained() {
        use filar_agent::background::JobState;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.refresh_operations_with(|_| {
            let mut j = job("job-1", JobState::Done { exit_code: 0 });
            j.output_settled = false;
            vec![j]
        });
        assert!(app.operations_need_refresh(), "pipes not drained yet");
        app.refresh_operations_with(|_| vec![job("job-1", JobState::Done { exit_code: 0 })]);
        assert!(!app.operations_need_refresh());
    }

    #[test]
    fn ctrl_j_toggles_the_panel_and_esc_closes_it() {
        use crossterm::event::KeyCode;
        use filar_agent::background::JobState;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.refresh_operations_with(|_| {
            vec![
                job("job-1", JobState::Running),
                job("job-2", JobState::Running),
            ]
        });
        app.handle_key(ctrl_key('j'));
        assert!(app.side_panel.open);
        app.handle_key(key_event(KeyCode::Down));
        app.handle_key(key_event(KeyCode::Down));
        assert_eq!(app.side_panel.selected, 2);
        // Other keys keep going to the input while the panel is open.
        app.handle_key(key_event(KeyCode::Char('x')));
        assert_eq!(app.input, "x");
        app.handle_key(key_event(KeyCode::Esc));
        assert!(!app.side_panel.open);
        // Russian layout: Ctrl+о is the same physical key.
        app.handle_key(ctrl_key('о'));
        assert!(app.side_panel.open);
        app.handle_key(ctrl_key('j'));
        assert!(!app.side_panel.open);
    }

    /// #821: ages tick once a second while a job runs, and never otherwise.
    #[test]
    fn the_job_clock_ticks_only_while_a_job_runs() {
        use filar_agent::background::JobState;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let now = Instant::now();
        assert!(!app.job_clock_due(now), "no jobs");
        app.refresh_operations_with(|_| vec![job("job-1", JobState::Running)]);
        assert!(app.job_clock_due(now));
        assert!(!app.job_clock_due(now + Duration::from_millis(500)));
        assert!(app.job_clock_due(now + Duration::from_secs(1)));
        app.refresh_operations_with(|_| vec![job("job-1", JobState::Done { exit_code: 0 })]);
        assert!(!app.job_clock_due(now + Duration::from_secs(9)), "finished");
        assert!(!app.operations_need_refresh());
    }

    /// #811: what is on screen, not only the focus flag.
    #[test]
    fn a_closed_jobs_panel_leaves_a_wide_screen_until_ctrl_j() {
        use crossterm::event::KeyCode;
        use filar_agent::background::JobState;
        use ratatui::{backend::TestBackend, Terminal};
        let shown = |app: &mut App, width: u16| {
            let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
            term.draw(|f| crate::ui::render(f, app)).unwrap();
            let buf = term.backend().buffer();
            let text: String = buf.content().iter().map(|c| c.symbol()).collect();
            text.contains("operations")
        };
        for width in [80, 160] {
            for close in [key_event(KeyCode::Esc), ctrl_key('j')] {
                let mut app = App::new("local".into(), CommandConfirmMode::Always);
                app.refresh_operations_with(|_| vec![job("job-1", JobState::Running)]);
                assert_eq!(shown(&mut app, width), width == 160);
                app.handle_key(ctrl_key('j'));
                assert!(shown(&mut app, width));
                app.handle_key(close);
                assert!(!shown(&mut app, width), "{width}: closed");
                // Neither a finished job nor a new one brings it back.
                app.refresh_operations_with(|_| {
                    vec![
                        job("job-1", JobState::Done { exit_code: 0 }),
                        job("job-2", JobState::Running),
                    ]
                });
                assert!(!shown(&mut app, width), "{width}: came back by itself");
                app.handle_key(ctrl_key('j'));
                assert!(shown(&mut app, width) && app.side_panel.open);
            }
        }
    }

    /// #811: a closed fleet summary returns with a new operation, not with
    /// an update of the same one.
    #[test]
    fn a_new_fleet_operation_shows_its_summary_again() {
        use crossterm::event::KeyCode;
        let old = test_fleet_view();
        let new = test_fleet_view();
        assert!(new.operation > old.operation, "ids grow");
        let mut app = test_fleet_app(old.clone());
        let sid = app.active_session().id;
        let shown = |app: &App| {
            app.side_panel
                .visible(160, app.panel_content(), app.panel_has_content())
        };
        app.handle_key(ctrl_key('j'));
        app.handle_key(key_event(KeyCode::Esc));
        assert!(!shown(&app));
        app.handle_agent_event(TuiEvent::FleetSummary { session_id: sid, view: old });
        assert!(!shown(&app), "the same operation");
        app.handle_agent_event(TuiEvent::FleetSummary { session_id: sid, view: new });
        assert!(shown(&app), "a new operation");
        assert!(!app.side_panel.open, "without taking the keys");
    }

    #[test]
    fn ctrl_j_is_left_to_the_remote_pty_in_interactive_mode() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Interactive;
        app.handle_key(ctrl_key('j'));
        assert!(!app.side_panel.open);
    }

    #[test]
    fn overlay_esc_stays_the_overlays() {
        use crossterm::event::KeyCode;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.handle_key(ctrl_key('j'));
        app.toggle_help_overlay();
        app.handle_key(key_event(KeyCode::Esc));
        assert!(!app.help_overlay_visible);
        assert!(
            app.side_panel.open,
            "Esc closed the overlay on top, not the panel"
        );
        app.handle_key(key_event(KeyCode::Esc));
        assert!(!app.side_panel.open);
    }

    fn ctrl_key(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::CONTROL,
        )
    }

    #[test]
    fn ctrl_c_is_noop_in_normal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(ctrl_key('c'));
        assert!(
            !app.should_quit,
            "Ctrl+C must do nothing in Normal when no work is active"
        );
        // Russian layout equivalent (с) is likewise a no-op.
        app.handle_key(ctrl_key('с'));
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_q_quits_in_normal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(ctrl_key('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_q_russian_layout_quits() {
        // й = q in ЙЦУКЕН layout.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(ctrl_key('й'));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_z_is_noop_in_normal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(ctrl_key('z'));
        assert!(!app.should_quit);
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[test]
    fn ctrl_z_cancels_in_thinking() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.handle_key(ctrl_key('z'));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(!app.agent_running);
        assert!(!app.should_quit, "Ctrl+Z cancels, it must not quit");
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(s)) if s == "Cancelled."));
    }

    #[test]
    fn ctrl_z_russian_layout_cancels_in_thinking() {
        // я = z in ЙЦУКЕН layout.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.handle_key(ctrl_key('я'));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(!app.agent_running);
    }

    #[test]
    fn ctrl_c_cancels_in_thinking() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.handle_key(ctrl_key('c'));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(!app.agent_running);
        assert!(!app.should_quit, "Ctrl+C cancels, it must not quit");
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(s)) if s == "Cancelled."));
    }

    #[test]
    fn ctrl_c_russian_layout_cancels_in_thinking() {
        // с = c in ЙЦУКЕН layout.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.handle_key(ctrl_key('с'));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(!app.agent_running);
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_q_quits_in_thinking() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.handle_key(ctrl_key('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_q_and_z_are_forwarded_in_interactive() {
        // In Interactive the global hotkey gate is bypassed: ^Q/^Z must reach
        // the PTY as raw control bytes (Ctrl+Q=0x11, Ctrl+Z=0x1A), NOT trigger
        // quit()/cancel_work(). Only Ctrl+T leaves interactive mode.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Interactive;

        app.handle_key(ctrl_key('q'));
        assert!(!app.should_quit, "^Q must not quit in Interactive");
        assert_eq!(app.mode, AppMode::Interactive);

        app.handle_key(ctrl_key('z'));
        assert_eq!(
            app.mode,
            AppMode::Interactive,
            "^Z must not cancel in Interactive"
        );
        assert!(!app.should_quit);

        let bytes = app
            .pending_term_input
            .clone()
            .expect("keys should be forwarded to the PTY");
        assert!(
            bytes.contains(&0x11),
            "Ctrl+Q should forward 0x11, got {bytes:?}"
        );
        assert!(
            bytes.contains(&0x1a),
            "Ctrl+Z should forward 0x1A, got {bytes:?}"
        );
    }

    #[test]
    fn push_error_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let rev_before = app.message_rev;
        app.push_error("boom".into());
        assert!(app.message_rev > rev_before);
        assert!(matches!(app.messages.last(), Some(ChatBlock::Error(s)) if s == "boom"));
    }

    #[test]
    fn push_system_log_dedups_consecutive_lines() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let before = app.messages.len();

        app.push_system_log("ssh: reader: channel closed".into());
        app.push_system_log("ssh: reader: channel closed".into());
        app.push_system_log("ssh: reader: channel closed".into());

        // Only one block added; it carries the "… x3" counter.
        assert_eq!(app.messages.len(), before + 1);
        assert!(
            matches!(app.messages.last(), Some(ChatBlock::System(s)) if s == "ssh: reader: channel closed … x3"),
            "got: {:?}",
            app.messages.last()
        );
    }

    #[test]
    fn push_system_log_new_line_breaks_dedup_run() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);

        app.push_system_log("first".into());
        app.push_system_log("second".into());
        app.push_system_log("second".into());

        // Two distinct System blocks; the second collapsed the repeat.
        assert!(
            matches!(&app.messages[app.messages.len() - 2], ChatBlock::System(s) if s == "first")
        );
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(s)) if s == "second … x2"));
    }

    #[test]
    fn push_system_log_dedup_key_is_full_line_not_truncated() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        // Narrow chat so both lines clamp to the same rendered text, but their
        // full forms differ only past the clamp point.
        app.chat_area.width = 10;
        let before = app.messages.len();

        app.push_system_log("abcdefghij1".into());
        app.push_system_log("abcdefghij2".into());

        // Distinct full lines → two separate blocks, NOT collapsed into "… x2".
        assert_eq!(app.messages.len(), before + 2);
        for m in &app.messages[before..] {
            match m {
                ChatBlock::System(s) => {
                    assert!(!s.contains(" x2"), "distinct lines must not dedup: {s}");
                    assert!(s.chars().count() <= 10, "clamped to width: {s}");
                }
                other => panic!("expected System, got {other:?}"),
            }
        }
    }

    #[test]
    fn push_system_log_repeat_clamps_suffix_within_width() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area.width = 8;
        let before = app.messages.len();

        for _ in 0..5 {
            app.push_system_log("hello".into());
        }

        // Same full line collapses into a single block…
        assert_eq!(app.messages.len(), before + 1);
        // …and the rendered text (including the "… xN" suffix) stays within
        // the chat width.
        match app.messages.last() {
            Some(ChatBlock::System(s)) => {
                assert!(
                    s.chars().count() <= 8,
                    "final rendered string must be clamped to width: {s} ({} chars)",
                    s.chars().count()
                );
            }
            other => panic!("expected System, got {other:?}"),
        }
    }

    #[test]
    fn enter_interactive_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let rev_before = app.message_rev;
        let model = crate::terminal::TerminalModel::new(80, 24);
        app.enter_interactive(model);
        assert!(app.message_rev > rev_before);
        assert_eq!(app.mode, AppMode::Interactive);
    }

    #[test]
    fn exit_interactive_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let model = crate::terminal::TerminalModel::new(80, 24);
        app.enter_interactive(model);
        let rev_before = app.message_rev;
        app.exit_interactive();
        assert!(app.message_rev > rev_before);
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[test]
    fn agent_text_response_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let rev_before = app.message_rev;
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::Finished("hello".into()),
        });
        assert!(app.message_rev > rev_before);
    }

    #[test]
    fn agent_error_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let rev_before = app.message_rev;
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::Error("oops".into()),
        });
        assert!(app.message_rev > rev_before);
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[test]
    fn agent_command_executed_inplace_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        // Push a Command block without output — this is the one that will be
        // updated in-place by CommandExecuted.
        app.push_message(ChatBlock::Command {
            command: "ls".into(),
            explanation: String::new(),
            output: None,
            approved: false,
            tool: None,
        });
        let rev_before = app.message_rev;
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::CommandFinished {
                proposal_id: None,
                command: "ls".into(),
                output: "file1\nfile2".into(),
                denied: false,
                exit_code: None,
                duration_ms: None,
            },
        });
        assert!(
            app.message_rev > rev_before,
            "in-place update must bump rev"
        );
        // Verify the block was updated in-place, not duplicated.
        assert_eq!(app.messages.len(), 2); // system + command (updated)
    }

    #[test]
    fn confirmation_response_bumps_message_rev() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let (tx, _rx) = oneshot::channel();
        app.pending_confirm = Some(PendingConfirm::new(
            "rm -rf /tmp/test".into(),
            "cleanup".into(),
            false,
            tx,
        ));
        app.mode = AppMode::Confirming;
        let rev_before = app.message_rev;

        // Press 'a' to approve.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('a'),
            crossterm::event::KeyModifiers::NONE,
        ));

        assert!(app.message_rev > rev_before);
        assert_eq!(app.mode, AppMode::Thinking);
    }

    // ----- Mouse / scroll tests (issue #15) -----

    /// Helper: create a mouse scroll event.
    fn mouse_event(
        kind: crossterm::event::MouseEventKind,
        col: u16,
        row: u16,
    ) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_scroll_up_increases_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        // Simulate a chat area with content (set chat_area so clamp_scroll works).
        app.chat_area = Rect::new(0, 1, 80, 24); // y=1, height=24
                                                 // Fill cache with enough lines so scroll is possible.
        app.layout_cache.lines = (0..50)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        // visible_height = 24 - 2 = 22; max_scroll = 50 - 22 = 28

        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::ScrollUp,
            10,
            10,
        ));
        assert_eq!(app.scroll, 3);
    }

    #[test]
    fn mouse_scroll_down_decreases_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..50)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        app.scroll = 10;

        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::ScrollDown,
            10,
            10,
        ));
        assert_eq!(app.scroll, 7); // 10 - 3 = 7
    }

    #[test]
    fn mouse_scroll_down_clamps_to_zero() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..50)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        app.scroll = 2;

        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::ScrollDown,
            10,
            10,
        ));
        assert_eq!(app.scroll, 0); // 2 - 3 saturates to 0
    }

    #[test]
    fn mouse_scroll_up_clamps_to_max() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..30)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        // visible_height = 24 (borderless); max_scroll = 30 - 24 = 6

        // Scroll up many times to exceed max.
        for _ in 0..10 {
            app.handle_mouse(mouse_event(
                crossterm::event::MouseEventKind::ScrollUp,
                10,
                10,
            ));
        }
        assert_eq!(app.scroll, 6); // clamped to max_scroll
    }

    #[test]
    fn mouse_ignored_outside_chat_area() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..50)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();

        // Click outside chat area (row 0 is above chat_area.y=1).
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::ScrollUp,
            10,
            0,
        ));
        assert_eq!(app.scroll, 0); // no change
    }

    #[test]
    fn mouse_ignored_in_interactive_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Interactive;
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..50)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();

        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::ScrollUp,
            10,
            10,
        ));
        assert_eq!(app.scroll, 0); // no change in Interactive mode
    }

    #[test]
    fn end_key_resets_scroll_when_input_empty() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.scroll = 15;
        // Input is empty by default.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn end_key_moves_cursor_when_input_nonempty() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "hello".into();
        app.cursor_pos = 0;
        app.scroll = 15;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.cursor_pos, 5); // cursor at end of "hello"
        assert_eq!(app.scroll, 15); // scroll unchanged
    }

    #[test]
    fn end_key_resets_scroll_in_thinking_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.scroll = 20;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn end_key_resets_scroll_in_confirming_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let (tx, _rx) = oneshot::channel();
        app.pending_confirm = Some(PendingConfirm::new("ls".into(), "test".into(), false, tx));
        app.mode = AppMode::Confirming;
        app.scroll = 12;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.scroll, 0);
        assert_eq!(app.mode, AppMode::Confirming); // still confirming
    }

    #[test]
    fn page_up_clamps_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..30)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        // visible_height = 24 (borderless); max_scroll = 30 - 24 = 6

        // PageUp many times to exceed max.
        for _ in 0..5 {
            app.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::PageUp,
                crossterm::event::KeyModifiers::NONE,
            ));
        }
        // 5 * 5 = 25, clamped to 6
        assert_eq!(app.scroll, 6);
    }

    // ----- Hit-testing tests (issue #16) -----

    /// Helper: set up an app with a chat area and cached lines for hit-testing.
    fn make_hit_test_app() -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        // Chat area: x=0, y=1, w=80, h=24 (borderless: full 80x24 is visible)
        app.chat_area = Rect::new(0, 1, 80, 24);
        // Input area: x=0, y=26, w=80, h=5 (borderless: prompt at col 0-1)
        app.input_area = Rect::new(0, 26, 80, 5);
        // Status bar: y=0, h=1
        app.status_bar_area = Rect::new(0, 0, 80, 1);
        // Help bar: y=31, h=1
        app.help_bar_area = Rect::new(0, 31, 80, 1);
        // 50 cached lines → scrollbar visible (50 > 24)
        app.layout_cache.lines = (0..50)
            .map(|i| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw(format!("line {i}")),
                block_index: Some(i),
                region: crate::ui::layout_cache::LineRegion::Body,
            })
            .collect();
        // scroll = 0 → bottom; skip = 50 - 24 = 26
        app
    }

    #[test]
    fn hit_test_chat_content() {
        let app = make_hit_test_app();
        // Click at col=5, row=1 (first content row, borderless)
        // skip = 26, inner_row = 0, line_idx = 26
        let zone = app.hit_test(5, 1);
        assert_eq!(zone, HitZone::Chat { line_idx: 26 });
    }

    #[test]
    fn hit_test_chat_empty_below_content() {
        let mut app = make_hit_test_app();
        // Only 5 lines → no overflow, scrollbar hidden.
        app.layout_cache.lines.truncate(5);
        app.scroll = 0;
        // Click at row=20 (inner_row=19), but only 5 lines total → ChatEmpty
        let zone = app.hit_test(5, 20);
        assert_eq!(zone, HitZone::ChatEmpty);
    }

    #[test]
    fn hit_test_scrollbar() {
        let app = make_hit_test_app();
        // Scrollbar = rightmost column of chat area (col=79), borderless (row 1..24)
        let zone = app.hit_test(79, 10);
        assert_eq!(zone, HitZone::Scrollbar);
    }

    #[test]
    fn hit_test_scrollbar_not_visible_when_content_fits() {
        let mut app = make_hit_test_app();
        // Only 5 lines → fits in visible_height=24, no scrollbar.
        app.layout_cache.lines.truncate(5);
        // Click at rightmost column → scrollbar not visible, col=79 excluded
        // from chat content → Outside.
        let zone = app.hit_test(79, 10);
        assert_eq!(zone, HitZone::Outside);
    }

    #[test]
    fn hit_test_input() {
        let app = make_hit_test_app();
        // Click inside the input area.
        let zone = app.hit_test(5, 27);
        assert_eq!(zone, HitZone::Input);
    }

    #[test]
    fn hit_test_status_bar() {
        let app = make_hit_test_app();
        let zone = app.hit_test(5, 0);
        assert_eq!(zone, HitZone::StatusBar);
    }

    #[test]
    fn hit_test_help_bar() {
        let app = make_hit_test_app();
        let zone = app.hit_test(5, 31);
        assert_eq!(zone, HitZone::HelpBar);
    }

    #[test]
    fn hit_test_outside() {
        let app = make_hit_test_app();
        // Click way outside any area.
        let zone = app.hit_test(200, 200);
        assert_eq!(zone, HitZone::Outside);
    }

    #[test]
    fn hit_test_scroll_indicator() {
        let mut app = make_hit_test_app();
        // Set up a fake indicator area inside the chat area.
        app.indicator_area = Rect::new(70, 22, 8, 1);
        let zone = app.hit_test(72, 22);
        assert_eq!(zone, HitZone::ScrollIndicator);
    }

    #[test]
    fn hit_test_line_idx_with_scroll() {
        let mut app = make_hit_test_app();
        // scroll=10 → skip = 50 - 24 - 10 = 16
        app.scroll = 10;
        // Click at row=1 (inner_row=0) → line_idx = 16
        let zone = app.hit_test(5, 1);
        assert_eq!(zone, HitZone::Chat { line_idx: 16 });
    }

    // ----- Scrollbar drag tests -----

    #[test]
    fn scrollbar_drag_sets_scroll_proportionally() {
        let mut app = make_hit_test_app();
        // visible_height = 24, max_scroll = 50 - 24 = 26
        // Drag to top of track (row=1, relative_row=0):
        // skip = 0 * 26 / 23 = 0, scroll = 26 - 0 = 26 (top)
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            79,
            1,
        ));
        assert_eq!(app.scroll, 26);
        assert_eq!(app.mouse_drag, Some(DragKind::Scrollbar));

        // Drag to bottom of track (row=24, relative_row=23):
        // track_span = 24 - 1 = 23, skip = 23 * 26 / 23 = 26, scroll = 26 - 26 = 0
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            79,
            24,
        ));
        assert_eq!(app.scroll, 0, "drag to bottom should reach scroll=0");
    }

    #[test]
    fn scrollbar_mouse_up_clears_drag() {
        let mut app = make_hit_test_app();
        app.mouse_drag = Some(DragKind::Scrollbar);
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            79,
            10,
        ));
        assert_eq!(app.mouse_drag, None);
    }

    // ----- Click indicator → scroll = 0 -----

    #[test]
    fn click_indicator_resets_scroll() {
        let mut app = make_hit_test_app();
        app.scroll = 15;
        app.indicator_area = Rect::new(70, 22, 8, 1);
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            72,
            22,
        ));
        assert_eq!(app.scroll, 0);
    }

    // ----- Click input → cursor_pos -----

    #[test]
    fn click_input_sets_cursor() {
        let mut app = make_hit_test_app();
        app.mode = AppMode::Normal;
        app.input = "hello world test".into(); // 16 chars
                                               // input_area = x=0, y=26, w=80, h=5 (borderless: prompt at col 0-1)
                                               // inner_x=2, inner_y=26, inner_width=78
                                               // Click at col=4, row=26 → relative_col=2, relative_row=0 → cursor_pos=2
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            4,
            26,
        ));
        assert_eq!(app.cursor_pos, 2);
    }

    #[test]
    fn click_input_second_row_sets_cursor() {
        let mut app = make_hit_test_app();
        app.mode = AppMode::Normal;
        // 80 chars → wraps to 2 lines at inner_width=78
        app.input = "a".repeat(80);
        // Click at col=2, row=27 (second row of input, relative_row=1)
        // cursor_pos = 1 * 78 + 0 = 78
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            2,
            27,
        ));
        assert_eq!(app.cursor_pos, 78);
    }

    #[test]
    fn click_input_clamps_to_end() {
        let mut app = make_hit_test_app();
        app.mode = AppMode::Normal;
        app.input = "hi".into(); // 2 chars
                                 // Click far right → cursor_pos clamped to 2
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            70,
            26,
        ));
        assert_eq!(app.cursor_pos, 2);
    }

    #[test]
    fn click_input_ignored_in_thinking_mode() {
        let mut app = make_hit_test_app();
        app.mode = AppMode::Thinking;
        app.input = "hello".into();
        app.cursor_pos = 0;
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            4,
            26,
        ));
        assert_eq!(app.cursor_pos, 0); // no change in Thinking mode
    }

    // ----- Confirm modal tests (issue #17) -----

    /// Helper: set up an app in Confirming mode with a pending confirmation.
    fn make_confirm_app(destructive: bool) -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let (_tx, _rx) = oneshot::channel::<bool>();
        // We need the tx to stay alive so respond_to doesn't fail silently;
        // but for tests we just check mode/message changes.
        // Use a fresh sender that we drop to simulate a real channel.
        let (tx, _rx2) = oneshot::channel::<bool>();
        app.pending_confirm = Some(PendingConfirm::new(
            "rm -rf /tmp/test".into(),
            "cleanup".into(),
            destructive,
            tx,
        ));
        app.mode = AppMode::Confirming;
        app.confirm_selected = false; // safe default
        app
    }

    /// Helper: create a key event.
    fn key_event(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    #[test]
    fn confirm_selected_defaults_to_deny() {
        let app = make_confirm_app(false);
        assert!(!app.confirm_selected, "default should be Deny (false)");
    }

    #[test]
    fn tab_toggles_confirm_selected() {
        let mut app = make_confirm_app(false);
        assert!(!app.confirm_selected);
        app.handle_key(key_event(crossterm::event::KeyCode::Tab));
        assert!(app.confirm_selected, "Tab should toggle to Approve");
        app.handle_key(key_event(crossterm::event::KeyCode::Tab));
        assert!(!app.confirm_selected, "Tab should toggle back to Deny");
    }

    #[test]
    fn left_arrow_toggles_confirm_selected() {
        let mut app = make_confirm_app(false);
        app.handle_key(key_event(crossterm::event::KeyCode::Left));
        assert!(app.confirm_selected);
        app.handle_key(key_event(crossterm::event::KeyCode::Left));
        assert!(!app.confirm_selected);
    }

    #[test]
    fn right_arrow_toggles_confirm_selected() {
        let mut app = make_confirm_app(false);
        app.handle_key(key_event(crossterm::event::KeyCode::Right));
        assert!(app.confirm_selected);
    }

    #[test]
    fn enter_activates_selected_default_deny() {
        let mut app = make_confirm_app(false);
        // Default is Deny → Enter should deny.
        app.handle_key(key_event(crossterm::event::KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Thinking);
        assert!(app.pending_confirm.is_none());
        // Last message should be a Command with approved=false.
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved, "Enter on default Deny should deny");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn enter_after_tab_activates_approve() {
        let mut app = make_confirm_app(false);
        app.handle_key(key_event(crossterm::event::KeyCode::Tab));
        assert!(app.confirm_selected);
        app.handle_key(key_event(crossterm::event::KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(*approved, "Enter after Tab should approve");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn letter_a_approves_directly() {
        let mut app = make_confirm_app(false);
        app.handle_key(key_event(crossterm::event::KeyCode::Char('a')));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(*approved);
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn letter_d_denies_directly() {
        let mut app = make_confirm_app(false);
        app.handle_key(key_event(crossterm::event::KeyCode::Char('d')));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved);
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn russian_layout_approve() {
        let mut app = make_confirm_app(false);
        // ф = a in ЙЦУКЕН layout
        app.handle_key(key_event(crossterm::event::KeyCode::Char('ф')));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(*approved);
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn russian_layout_deny() {
        let mut app = make_confirm_app(false);
        // в = d in ЙЦУКЕН layout
        app.handle_key(key_event(crossterm::event::KeyCode::Char('в')));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved);
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn ctrl_c_denies_without_quit_in_confirming() {
        let mut app = make_confirm_app(false);
        app.handle_key(ctrl_key('c'));
        assert!(!app.should_quit, "Ctrl+C denies but must not quit");
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved, "Ctrl+C should deny the pending command");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn ctrl_c_russian_layout_denies_without_quit_in_confirming() {
        let mut app = make_confirm_app(false);
        app.handle_key(ctrl_key('с'));
        assert!(!app.should_quit);
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved, "Ctrl+С should deny the pending command");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn ctrl_q_denies_and_quits_in_confirming() {
        let mut app = make_confirm_app(false);
        app.handle_key(ctrl_key('q'));
        assert!(app.should_quit);
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved, "Ctrl+Q should deny the pending command");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn ctrl_z_denies_without_quit_in_confirming() {
        let mut app = make_confirm_app(false);
        app.handle_key(ctrl_key('z'));
        assert!(!app.should_quit, "Ctrl+Z denies but must not quit");
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved, "Ctrl+Z should deny the pending command");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn confirm_selected_resets_on_new_request() {
        let mut app = make_confirm_app(false);
        // Toggle to Approve.
        app.handle_key(key_event(crossterm::event::KeyCode::Tab));
        assert!(app.confirm_selected);
        // Simulate a new confirmation request.
        let (tx, _rx) = oneshot::channel::<bool>();
        app.handle_agent_event(TuiEvent::ConfirmationRequest {
            session_id: app.sessions[0].id,
            command: "ls".into(),
            explanation: "list".into(),
            destructive: false,
            respond_to: tx,
        });
        assert!(!app.confirm_selected, "new request should reset to Deny");
    }

    #[test]
    fn mouse_click_approve_button() {
        let mut app = make_confirm_app(false);
        // Simulate button areas (set during render).
        // Approve button at col 20-34, row 10.
        app.confirm_button_areas
            .push((Rect::new(20, 10, 15, 1), true));
        // Deny button at col 38-50, row 10.
        app.confirm_button_areas
            .push((Rect::new(38, 10, 13, 1), false));
        // Click on Approve.
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            25,
            10,
        ));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(*approved, "clicking Approve should approve");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn mouse_click_deny_button() {
        let mut app = make_confirm_app(false);
        app.confirm_button_areas
            .push((Rect::new(20, 10, 15, 1), true));
        app.confirm_button_areas
            .push((Rect::new(38, 10, 13, 1), false));
        // Click on Deny.
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            42,
            10,
        ));
        assert_eq!(app.mode, AppMode::Thinking);
        if let Some(ChatBlock::Command { approved, .. }) = app.messages.last() {
            assert!(!*approved, "clicking Deny should deny");
        } else {
            panic!("expected Command block");
        }
    }

    #[test]
    fn mouse_hover_does_not_change_confirm_selected() {
        let mut app = make_confirm_app(false);
        app.confirm_button_areas
            .push((Rect::new(20, 10, 15, 1), true));
        app.confirm_button_areas
            .push((Rect::new(38, 10, 13, 1), false));
        // Hover over Approve — hovered_button updates but confirm_selected stays Deny.
        app.handle_mouse(mouse_event(crossterm::event::MouseEventKind::Moved, 25, 10));
        assert_eq!(app.hovered_button, Some(true));
        assert!(
            !app.confirm_selected,
            "hover must NOT change confirm_selected"
        );
        // Hover over Deny — hovered_button updates, confirm_selected unchanged.
        app.handle_mouse(mouse_event(crossterm::event::MouseEventKind::Moved, 42, 10));
        assert_eq!(app.hovered_button, Some(false));
        assert!(!app.confirm_selected);
        // Hover outside buttons — hovered_button clears.
        app.handle_mouse(mouse_event(crossterm::event::MouseEventKind::Moved, 0, 0));
        assert_eq!(app.hovered_button, None);
        assert!(!app.confirm_selected);
    }

    #[test]
    fn repeated_hover_does_not_change_confirm_selected() {
        let mut app = make_confirm_app(false);
        app.confirm_button_areas
            .push((Rect::new(20, 10, 15, 1), true));
        app.confirm_button_areas
            .push((Rect::new(38, 10, 13, 1), false));
        // Multiple hovers over Approve — confirm_selected must remain false.
        for _ in 0..3 {
            app.handle_mouse(mouse_event(crossterm::event::MouseEventKind::Moved, 25, 10));
            assert!(!app.confirm_selected);
        }
        // Hover over Deny, then back over Approve — still must remain false.
        app.handle_mouse(mouse_event(crossterm::event::MouseEventKind::Moved, 42, 10));
        app.handle_mouse(mouse_event(crossterm::event::MouseEventKind::Moved, 25, 10));
        assert!(
            !app.confirm_selected,
            "hover must never change confirm_selected"
        );
    }

    #[test]
    fn hit_test_confirm_button_overrides_chat() {
        let mut app = make_hit_test_app();
        app.mode = AppMode::Confirming;
        // Place a confirm button over the chat area.
        app.confirm_button_areas
            .push((Rect::new(5, 5, 15, 1), true));
        // Hit-test at a point inside the button — should be ConfirmButton, not Chat.
        let zone = app.hit_test(7, 5);
        assert_eq!(zone, HitZone::ConfirmButton(true));
    }

    #[test]
    fn confirm_state_cleared_after_response() {
        let mut app = make_confirm_app(false);
        // Populate button areas as if rendered.
        app.confirm_button_areas
            .push((Rect::new(20, 10, 15, 1), true));
        app.confirm_button_areas
            .push((Rect::new(38, 10, 13, 1), false));
        app.hovered_button = Some(true);

        // Deny via keyboard.
        app.handle_key(key_event(crossterm::event::KeyCode::Char('d')));

        // After response, modal state should be cleared.
        assert!(
            app.confirm_button_areas.is_empty(),
            "button areas should be cleared"
        );
        assert_eq!(app.hovered_button, None, "hovered_button should be cleared");

        // Hit-test in the former button area should NOT return ConfirmButton.
        let zone = app.hit_test(25, 10);
        assert!(
            !matches!(zone, HitZone::ConfirmButton(_)),
            "stale button area should not swallow clicks after modal closes"
        );
    }

    // ---- Collapse / expand tests (issue #18) ----

    fn make_command_app(output_lines: usize) -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        let output = (0..output_lines)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.messages.push(ChatBlock::Command {
            command: "test".into(),
            explanation: "".into(),
            output: Some(output),
            approved: true,
            tool: None,
        });
        app
    }

    #[test]
    fn collapsed_set_defaults_long_output_collapsed() {
        let app = make_command_app(50);
        let collapsed = app.collapsed_set();
        assert!(
            collapsed.contains(&0),
            "50-line output should be collapsed by default"
        );
    }

    #[test]
    fn collapsed_set_defaults_short_output_not_collapsed() {
        let app = make_command_app(3);
        let collapsed = app.collapsed_set();
        assert!(
            !collapsed.contains(&0),
            "3-line output should not be collapsed by default"
        );
    }

    #[test]
    fn collapsed_set_respects_expand_override() {
        let mut app = make_command_app(50);
        app.collapsed_overrides.insert(0, false);
        let collapsed = app.collapsed_set();
        assert!(
            !collapsed.contains(&0),
            "override=false should expand even long output"
        );
    }

    #[test]
    fn collapsed_set_respects_collapse_override() {
        let mut app = make_command_app(3);
        app.collapsed_overrides.insert(0, true);
        let collapsed = app.collapsed_set();
        assert!(
            collapsed.contains(&0),
            "override=true should collapse even short output"
        );
    }

    #[test]
    fn toggle_collapse_from_default_collapsed_to_expanded() {
        let mut app = make_command_app(50);
        assert!(app.collapsed_set().contains(&0));
        // Simulate toggle via the private method's logic.
        app.collapsed_overrides.insert(0, false);
        assert!(!app.collapsed_set().contains(&0));
    }

    #[test]
    fn toggle_collapse_from_default_expanded_to_collapsed() {
        let mut app = make_command_app(3);
        assert!(!app.collapsed_set().contains(&0));
        app.collapsed_overrides.insert(0, true);
        assert!(app.collapsed_set().contains(&0));
    }

    #[test]
    fn toggle_collapse_increments_message_rev() {
        let mut app = make_command_app(50);
        let rev_before = app.message_rev;
        app.toggle_collapse(0);
        assert_ne!(
            app.message_rev, rev_before,
            "message_rev must change on toggle_collapse"
        );
        // Toggle back — rev must change again.
        let rev_after = app.message_rev;
        app.toggle_collapse(0);
        assert_ne!(
            app.message_rev, rev_after,
            "message_rev must change on second toggle"
        );
    }

    // ---- Mouse click routing tests (issue #18 review) ----

    #[test]
    fn mouse_click_output_toggle_toggles_collapse() {
        let mut app = make_command_app(50);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = vec![
            crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("header"),
                block_index: Some(0),
                region: crate::ui::layout_cache::LineRegion::Header,
            },
            crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("toggle"),
                block_index: Some(0),
                region: crate::ui::layout_cache::LineRegion::OutputToggle,
            },
        ];
        // Click the OutputToggle line (row 2 → inner_row=1 → line_idx 1, borderless).
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            5,
            2,
        ));
        assert!(
            app.collapsed_overrides.contains_key(&0),
            "OutputToggle click should toggle collapse"
        );
    }

    #[test]
    fn mouse_click_command_header_with_output_toggles_collapse() {
        let mut app = make_command_app(50);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::raw("header"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Header,
        }];
        // Click the Header line (row 1 → inner_row=0 → line_idx 0, borderless).
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            5,
            1,
        ));
        assert!(
            app.collapsed_overrides.contains_key(&0),
            "Header click should toggle collapse for Command with output"
        );
    }

    #[test]
    fn mouse_click_command_header_without_output_no_toggle() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.messages.push(ChatBlock::Command {
            command: "pending".into(),
            explanation: "".into(),
            output: None,
            approved: false,
            tool: None,
        });
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::raw("header"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Header,
        }];
        // Click the Header line — should NOT toggle (no output).
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            5,
            2,
        ));
        assert!(
            !app.collapsed_overrides.contains_key(&0),
            "Header click should not toggle for Command without output"
        );
    }

    #[test]
    fn mouse_click_body_does_not_toggle_collapse() {
        let mut app = make_command_app(50);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = vec![
            crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("header"),
                block_index: Some(0),
                region: crate::ui::layout_cache::LineRegion::Header,
            },
            crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("body"),
                block_index: Some(0),
                region: crate::ui::layout_cache::LineRegion::Body,
            },
        ];
        // Click the Body line (row 3 → line_idx 1).
        app.handle_mouse(mouse_event(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            5,
            3,
        ));
        assert!(
            !app.collapsed_overrides.contains_key(&0),
            "Body click should not toggle collapse"
        );
    }

    // ── Streaming tests ─────────────────────────────────────────────────

    #[test]
    fn text_delta_creates_new_agent_block() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Hello".into()),
        });

        assert!(app.streaming);
        assert_eq!(app.messages.len(), 1);
        match &app.messages[0] {
            ChatBlock::Agent(text) => assert_eq!(text, "Hello"),
            _ => panic!("expected Agent block"),
        }
    }

    #[test]
    fn text_delta_appends_when_streaming() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Hello".into()),
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta(" world".into()),
        });

        assert!(app.streaming);
        assert_eq!(app.messages.len(), 1);
        match &app.messages[0] {
            ChatBlock::Agent(text) => assert_eq!(text, "Hello world"),
            _ => panic!("expected Agent block"),
        }
    }

    #[test]
    fn finished_finalizes_streaming_block() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        // Stream some text.
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Partial".into()),
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta(" response".into()),
        });
        assert!(app.streaming);

        // Finished replaces with authoritative text.
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::Finished("Partial response — finalized".into()),
        });

        assert!(!app.streaming);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.messages.len(), 1);
        match &app.messages[0] {
            ChatBlock::Agent(text) => assert_eq!(text, "Partial response — finalized"),
            _ => panic!("expected Agent block"),
        }
    }

    #[test]
    fn finished_empty_text_keeps_streaming_block() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Streamed text".into()),
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::Finished(String::new()),
        });

        assert!(!app.streaming);
        assert_eq!(app.messages.len(), 1);
        match &app.messages[0] {
            ChatBlock::Agent(text) => assert_eq!(text, "Streamed text"),
            _ => panic!("expected Agent block"),
        }
    }

    #[test]
    fn error_during_stream_adds_interrupted_marker() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Partial".into()),
        });
        assert!(app.streaming);

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::Error("network error".into()),
        });

        assert!(!app.streaming);
        assert_eq!(app.mode, AppMode::Normal);
        // Should have: Agent block (partial) + System (interrupted) + Error.
        assert_eq!(app.messages.len(), 3);
        assert!(matches!(&app.messages[1], ChatBlock::System(s) if s == "response interrupted"));
        assert!(matches!(&app.messages[2], ChatBlock::Error(_)));
    }

    #[test]
    fn confirmation_request_finalizes_streaming() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Let me check...".into()),
        });
        assert!(app.streaming);

        let (tx, _rx) = oneshot::channel::<bool>();
        app.handle_agent_event(TuiEvent::ConfirmationRequest {
            session_id: app.sessions[0].id,
            command: "ls".into(),
            explanation: "list files".into(),
            destructive: false,
            respond_to: tx,
        });

        assert!(!app.streaming);
        assert_eq!(app.mode, AppMode::Confirming);
    }

    #[test]
    fn confirmation_request_on_background_tab_switches_active() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.new_tab();
        let sid_a = app.sessions[0].id;
        app.active = 1;
        app.sessions[0].mode = AppMode::Thinking;
        app.sessions[0].agent_running = true;

        let (tx, mut rx) = oneshot::channel();
        app.handle_agent_event(TuiEvent::ConfirmationRequest {
            session_id: sid_a,
            command: "rm x".into(),
            explanation: "cleanup".into(),
            destructive: true,
            respond_to: tx,
        });

        assert_eq!(app.active, 0, "must auto-switch to originating tab");
        assert_eq!(app.sessions[0].mode, AppMode::Confirming);
        assert_eq!(app.sessions[1].mode, AppMode::Normal);
        assert!(app.sessions[0].pending_confirm.is_some());
        assert!(app.sessions[1].pending_confirm.is_none());

        app.handle_key(key_event(crossterm::event::KeyCode::Char('a')));
        assert_eq!(app.sessions[0].mode, AppMode::Thinking);
        assert_eq!(rx.try_recv(), Ok(true));
    }

    #[test]
    fn text_delta_no_autoscroll_when_user_scrolled_up() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;
        app.scroll = 5; // User scrolled up.

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("new text".into()),
        });

        // Scroll should NOT be reset to 0 — user is reading history.
        assert_eq!(app.scroll, 5);
    }

    #[test]
    fn text_delta_autoscroll_when_at_bottom() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;
        app.scroll = 0;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("new text".into()),
        });

        // Scroll stays at 0 (bottom).
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn spinner_char_cycles() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let c0 = app.spinner_char();
        app.tick = app.tick.wrapping_add(1);
        let c1 = app.spinner_char();
        app.tick = app.tick.wrapping_add(1);
        let c2 = app.spinner_char();

        // At least some frames should differ.
        // (In braille mode all 10 are unique; in ASCII 4 are unique.)
        assert_ne!(c0, c1, "spinner should advance");
        assert_ne!(c1, c2, "spinner should advance");
    }

    #[test]
    fn streaming_resets_on_new_agent_run() {
        // After Finished, a new TextDelta should create a new block (not append to old).
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.messages.clear();
        app.mode = AppMode::Thinking;

        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("First".into()),
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::Finished("First".into()),
        });
        assert!(!app.streaming);

        // New run.
        app.handle_agent_event(TuiEvent::Thinking);
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TextDelta("Second".into()),
        });

        assert!(app.streaming);
        assert_eq!(app.messages.len(), 2);
        match &app.messages[1] {
            ChatBlock::Agent(text) => assert_eq!(text, "Second"),
            _ => panic!("expected second Agent block"),
        }
    }

    // --- HelpAction and helpbar_zones tests ---

    #[test]
    fn helpbar_zones_init_empty() {
        let app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(app.helpbar_zones.is_empty());
    }

    #[test]
    fn help_action_quit_in_normal_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(!app.should_quit);
        app.execute_help_action(HelpAction::Quit);
        assert!(app.should_quit);
    }

    #[test]
    fn help_action_quit_in_thinking_quits() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.execute_help_action(HelpAction::Quit);
        assert!(app.should_quit, "Quit action should quit, even in Thinking");
    }

    #[test]
    fn help_action_cancelwork_in_thinking_cancels() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.agent_running = true;
        app.execute_help_action(HelpAction::CancelWork);
        assert_eq!(app.mode, AppMode::Normal);
        assert!(!app.agent_running);
        assert!(!app.should_quit);
    }

    #[test]
    fn help_action_terminal_toggles() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(!app.toggle_interactive);
        app.execute_help_action(HelpAction::Terminal);
        assert!(app.toggle_interactive);
    }

    #[test]
    fn help_action_password_enters_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.execute_help_action(HelpAction::Password);
        assert_eq!(app.mode, AppMode::PasswordInput);
    }

    #[test]
    fn help_action_shell_inserts_bang() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(app.input.is_empty());
        app.execute_help_action(HelpAction::Shell);
        assert_eq!(app.input, "!");
        assert_eq!(app.cursor_pos, 1, "cursor must sit past '!' (#337)");
    }

    #[test]
    fn help_action_shell_does_not_overwrite_nonempty() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "hello".into();
        app.execute_help_action(HelpAction::Shell);
        assert_eq!(app.input, "hello");
    }

    #[test]
    fn help_action_approve_denies_in_confirming() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.mode = AppMode::Confirming;
        app.pending_confirm = Some(PendingConfirm::new("ls".into(), "list".into(), false, tx));
        app.execute_help_action(HelpAction::Approve);
        assert_eq!(app.mode, AppMode::Thinking);
        assert!(rx.try_recv().unwrap());
    }

    #[test]
    fn help_action_deny_in_confirming() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.mode = AppMode::Confirming;
        app.pending_confirm = Some(PendingConfirm::new("rm".into(), "remove".into(), true, tx));
        app.execute_help_action(HelpAction::Deny);
        assert_eq!(app.mode, AppMode::Thinking);
        assert!(!rx.try_recv().unwrap());
    }

    #[test]
    fn help_action_cancel_in_password_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::PasswordInput;
        app.input = "secret".into();
        app.execute_help_action(HelpAction::Cancel);
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.input.is_empty());
    }

    #[test]
    fn help_action_switch_toggles_confirm_selected() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Confirming;
        assert!(!app.confirm_selected); // default = Deny
        app.execute_help_action(HelpAction::Switch);
        assert!(app.confirm_selected);
        app.execute_help_action(HelpAction::Switch);
        assert!(!app.confirm_selected);
    }

    // ----- Text selection tests (issue #21) -----

    #[test]
    fn selection_normalised_forward() {
        let sel = Selection {
            anchor_line: 5,
            anchor_col: 3,
            head_line: 10,
            head_col: 7,
        };
        let ((sl, sc), (el, ec)) = sel.normalised();
        assert_eq!((sl, sc), (5, 3));
        assert_eq!((el, ec), (10, 7));
    }

    #[test]
    fn selection_normalised_backward() {
        let sel = Selection {
            anchor_line: 10,
            anchor_col: 7,
            head_line: 5,
            head_col: 3,
        };
        let ((sl, sc), (el, ec)) = sel.normalised();
        assert_eq!((sl, sc), (5, 3));
        assert_eq!((el, ec), (10, 7));
    }

    #[test]
    fn selection_is_empty_when_anchor_equals_head() {
        let sel = Selection {
            anchor_line: 5,
            anchor_col: 3,
            head_line: 5,
            head_col: 3,
        };
        assert!(sel.is_empty());
    }

    #[test]
    fn selection_not_empty_when_different_line() {
        let sel = Selection {
            anchor_line: 5,
            anchor_col: 0,
            head_line: 6,
            head_col: 0,
        };
        assert!(!sel.is_empty());
    }

    #[test]
    fn selected_text_single_line() {
        let mut app = make_hit_test_app();
        // Line 26 = "line 26" — 7 chars
        app.selection = Some(Selection {
            anchor_line: 26,
            anchor_col: 0,
            head_line: 26,
            head_col: 4,
        });
        assert_eq!(app.selected_text().unwrap(), "line");
    }

    #[test]
    fn selected_output_keeps_original_emoji_instead_of_display_placeholders() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let text = "  | ✅ ok 👨\u{200d}💻";
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::from(text),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Output,
        }];
        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: 0,
            head_line: 0,
            head_col: "  | · ok ·".chars().count(),
        });
        assert_eq!(app.selected_chat_text(true).as_deref(), Some(text));
    }

    #[test]
    fn legacy_output_selection_maps_displayed_columns_to_the_original_text() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let text = "👨\u{200d}💻 a";
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::from(text),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Output,
        }];
        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: 2,
            head_line: 0,
            head_col: 3,
        });
        assert_eq!(app.selected_chat_text(true).as_deref(), Some("a"));

        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: 0,
            head_line: 0,
            head_col: 1,
        });
        assert_eq!(
            app.selected_chat_text(true).as_deref(),
            Some("👨\u{200d}💻")
        );

        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: 4,
            head_line: 0,
            head_col: 5,
        });
        assert_eq!(app.selected_chat_text(false).as_deref(), Some("a"));
    }

    #[test]
    fn legacy_selection_after_combining_mark_copies_the_clicked_ascii() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let text = "e\u{301}✅a";
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::from(text),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Output,
        }];
        // Legacy display is `é·a`: `a` occupies terminal cell 2, while its
        // displayed character offset is 3 because `é` contains two chars.
        let displayed = "e\u{301}·a";
        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: crate::ui::cell_to_char_col(displayed, 2),
            head_line: 0,
            head_col: crate::ui::cell_to_char_col(displayed, 3),
        });
        assert_eq!(app.selected_chat_text(true).as_deref(), Some("a"));
    }

    #[test]
    fn selected_text_multi_line() {
        let mut app = make_hit_test_app();
        // Lines 26-28: "line 26", "line 27", "line 28"
        app.selection = Some(Selection {
            anchor_line: 26,
            anchor_col: 5,
            head_line: 28,
            head_col: 2,
        });
        // From line 26 col 5: "26"
        // Full line 27: "line 27"
        // Line 28 cols 0-2: "li"
        assert_eq!(app.selected_text().unwrap(), "26\nline 27\nli");
    }

    #[test]
    fn selected_text_empty_returns_none() {
        let mut app = make_hit_test_app();
        app.selection = Some(Selection {
            anchor_line: 26,
            anchor_col: 3,
            head_line: 26,
            head_col: 3,
        });
        assert!(app.selected_text().is_none());
    }

    #[test]
    fn select_word_picks_non_whitespace_run() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::raw("hello world test"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Body,
        }];
        // Click on "world" at col 6 (the 'w')
        app.select_word(0, 6);
        let sel = app.selection.unwrap();
        assert_eq!(sel.anchor_col, 6);
        assert_eq!(sel.head_col, 11); // "world" = cols 6..11
    }

    #[test]
    fn select_word_at_start_of_line() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::raw("hello world"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Body,
        }];
        // Click at col 0
        app.select_word(0, 0);
        let sel = app.selection.unwrap();
        assert_eq!(sel.anchor_col, 0);
        assert_eq!(sel.head_col, 5); // "hello"
    }

    #[test]
    fn select_line_selects_entire_line() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::raw("hello world"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Body,
        }];
        app.select_line(0);
        let sel = app.selection.unwrap();
        assert_eq!(sel.anchor_col, 0);
        assert_eq!(sel.head_col, 11); // entire line
    }

    #[test]
    fn screen_to_line_col_maps_correctly() {
        let app = make_hit_test_app();
        // chat_area: x=0, y=1, w=80, h=24
        // 50 lines, scroll=0 → skip = 26
        // Click at col=5, row=1 → line_idx=26, char_col=5
        let (line_idx, char_col) = app.screen_to_line_col(5, 1).unwrap();
        assert_eq!(line_idx, 26);
        assert_eq!(char_col, 5);
    }

    #[test]
    fn screen_to_line_col_converts_combining_cells_to_character_offsets() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = ratatui::layout::Rect::new(0, 0, 20, 5);
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::from("e\u{301}a"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Output,
        }];
        assert_eq!(app.screen_to_line_col(1, 0), Some((0, 2)));
        assert_eq!(app.screen_to_line_col(2, 0), Some((0, 3)));
    }

    #[test]
    fn screen_to_line_col_excludes_scrollbar() {
        let app = make_hit_test_app();
        // col=79 is the scrollbar column → None
        assert!(app.screen_to_line_col(79, 10).is_none());
    }

    #[test]
    fn screen_to_line_col_returns_none_outside() {
        let app = make_hit_test_app();
        assert!(app.screen_to_line_col(200, 200).is_none());
    }

    #[test]
    fn mouse_down_in_chat_starts_selection() {
        let mut app = make_hit_test_app();
        // Click at col=5, row=1 → line 26, col 5
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        assert!(app.selection.is_some());
        assert_eq!(app.mouse_drag, Some(DragKind::Selection));
        let sel = app.selection.unwrap();
        assert_eq!(sel.anchor_line, 26);
        assert_eq!(sel.anchor_col, 5);
        assert_eq!(sel.head_line, 26);
        assert_eq!(sel.head_col, 5);
    }

    #[test]
    fn mouse_drag_updates_selection_head() {
        let mut app = make_hit_test_app();
        // Down at col=0, row=1 → line 26, col 0
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        // Drag to col=4, row=2 → line 27, col 4
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 4,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let sel = app.selection.unwrap();
        assert_eq!(sel.anchor_line, 26);
        assert_eq!(sel.anchor_col, 0);
        assert_eq!(sel.head_line, 27);
        assert_eq!(sel.head_col, 4);
    }

    #[test]
    fn mouse_up_clears_drag() {
        let mut app = make_hit_test_app();
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        assert_eq!(app.mouse_drag, None);
        // Empty selection should be cleared on mouse-up.
        assert!(app.selection.is_none());
    }

    #[test]
    fn push_message_clears_selection() {
        let mut app = make_hit_test_app();
        app.selection = Some(Selection {
            anchor_line: 26,
            anchor_col: 0,
            head_line: 26,
            head_col: 4,
        });
        app.push_message(ChatBlock::User("new message".into()));
        assert!(app.selection.is_none());
    }

    #[test]
    fn toast_text_none_when_no_toast() {
        let app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(app.toast_text().is_none());
    }

    #[test]
    fn toast_text_shown_when_active() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.toast = Some((
            "copied".to_string(),
            Instant::now() + Duration::from_secs(10),
        ));
        assert_eq!(app.toast_text().unwrap(), "copied");
    }

    #[test]
    fn toast_text_expired_returns_none() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.toast = Some((
            "copied".to_string(),
            Instant::now() - Duration::from_secs(1),
        ));
        assert!(app.toast_text().is_none());
    }

    #[test]
    fn header_click_non_collapsing_starts_selection() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        // A Header line for a User message (not a collapsible Command).
        app.layout_cache.lines = vec![crate::ui::layout_cache::RenderedLine {
            line: ratatui::text::Line::raw("  you"),
            block_index: Some(0),
            region: crate::ui::layout_cache::LineRegion::Header,
        }];
        app.messages = vec![ChatBlock::User("test".into())];
        // Click at col=3, row=1 (on the "you" header text)
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 3,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        // Should fall through to selection, not return early.
        assert!(app.selection.is_some());
        assert_eq!(app.mouse_drag, Some(DragKind::Selection));
    }

    // --- Interactive mouse tests ---

    fn make_interactive_app() -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Interactive;
        app.terminal = Some(TerminalModel::new(80, 24));
        app.terminal_area = Rect::new(0, 2, 80, 20);
        app
    }

    #[test]
    fn interactive_scroll_up_primary_screen() {
        let mut app = make_interactive_app();
        // Feed enough lines to create scrollback history.
        if let Some(t) = app.terminal.as_mut() {
            for _ in 0..30 {
                t.feed(b"line\n");
            }
        }
        // Scroll up — should scroll through scrollback.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        // No pending term input — scroll is internal.
        assert!(app.pending_term_input.is_none());
    }

    #[test]
    fn interactive_scroll_down_primary_screen() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            for _ in 0..30 {
                t.feed(b"line\n");
            }
            t.scroll_display(10);
        }
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        assert!(app.pending_term_input.is_none());
    }

    #[test]
    fn interactive_scroll_alt_screen_translates_to_arrows() {
        let mut app = make_interactive_app();
        // Enter alt screen mode via ESC sequence.
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1049h");
        }
        assert!(app.terminal.as_ref().unwrap().is_alt_screen());
        // Scroll up → should produce arrow key bytes.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        assert_eq!(input, b"\x1b[A\x1b[A\x1b[A");

        // Scroll down → should produce down arrow bytes.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        assert_eq!(input, b"\x1b[B\x1b[B\x1b[B");
    }

    #[test]
    fn interactive_mouse_outside_area_ignored() {
        let mut app = make_interactive_app();
        // Click below terminal area (row 23 > 2+20=22).
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 10,
            row: 23,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        assert!(app.pending_term_input.is_none());
    }

    #[test]
    fn interactive_sgr_mouse_mode_forwarded() {
        let mut app = make_interactive_app();
        // Enable SGR mouse mode via ESC sequence.
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1006h\x1b[?1002h"); // SGR + REPORT_CLICK
        }
        assert!(app.terminal.as_ref().unwrap().mouse_mode());

        // Left click at (col=10, row=5) → SGR: x=11, y=4 (1-based).
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        // SGR format: \x1b[<0;11;4M
        assert_eq!(input, b"\x1b[<0;11;4M");
    }

    #[test]
    fn interactive_sgr_mouse_release() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1006h\x1b[?1002h");
        }
        // Left button release at (col=20, row=10) → x=21, y=9.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 20,
            row: 10,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        // Release uses lowercase 'm'.
        assert_eq!(input, b"\x1b[<0;21;9m");
    }

    #[test]
    fn interactive_sgr_mouse_scroll() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1006h\x1b[?1002h");
        }
        // Scroll up → button code 64.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 15,
            row: 7,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        // x=16, y=6.
        assert_eq!(input, b"\x1b[<64;16;6M");
    }

    #[test]
    fn interactive_drag_select_sets_selection_without_pty_bytes() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"hello world\r\n");
        }
        // Down at vis (10, 3) → screen col=10, row=5 (area.y=2).
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        assert!(
            app.pending_term_input.is_none(),
            "select must not write to PTY"
        );
        assert_eq!(app.mouse_drag, Some(DragKind::Selection));
        let sel = app.selection.expect("selection started");
        assert_eq!(sel.anchor_line, 3);
        assert_eq!(sel.anchor_col, 10);

        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 15,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let sel = app.selection.expect("selection after drag");
        assert_eq!(sel.head_col, 15);
        assert!(app.pending_term_input.is_none());
    }

    #[test]
    fn interactive_drag_select_extracts_grid_text() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"hello world\r\n");
        }
        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: 0,
            head_line: 0,
            head_col: 5,
        });
        assert_eq!(app.selected_text().as_deref(), Some("hello"));
    }

    #[test]
    fn interactive_drag_select_wide_glyph_uses_grid_columns() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed("界abc\r\n".as_bytes());
        }
        app.selection = Some(Selection {
            anchor_line: 0,
            anchor_col: 2,
            head_line: 0,
            head_col: 4,
        });
        assert_eq!(app.selected_text().as_deref(), Some("ab"));
    }

    #[test]
    fn interactive_sgr_mouse_does_not_start_filar_selection() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1006h\x1b[?1002h");
        }
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        assert!(app.selection.is_none());
        assert!(app.take_term_input().is_some());
    }

    #[test]
    fn interactive_sgr_mouse_with_modifiers() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1006h\x1b[?1002h");
        }
        // Ctrl+Shift+Left click at (col=5, row=3) → x=6, y=2.
        // code = 0 + 4 (shift) + 16 (ctrl) = 20.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: crossterm::event::KeyModifiers::SHIFT
                | crossterm::event::KeyModifiers::CONTROL,
        });
        let input = app.take_term_input().unwrap();
        assert_eq!(input, b"\x1b[<20;6;2M");
    }

    #[test]
    fn encode_sgr_mouse_right_click() {
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        let result = encode_sgr_mouse(&m, 5, 3).unwrap();
        assert_eq!(result, b"\x1b[<2;5;3M");
    }

    #[test]
    fn encode_sgr_mouse_middle_drag() {
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Middle),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        let result = encode_sgr_mouse(&m, 10, 10).unwrap();
        assert_eq!(result, b"\x1b[<33;10;10M");
    }

    #[test]
    fn encode_sgr_mouse_motion_no_button() {
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        let result = encode_sgr_mouse(&m, 1, 1).unwrap();
        assert_eq!(result, b"\x1b[<35;1;1M");
    }

    // --- TerminalModel new methods tests ---

    #[test]
    fn terminal_model_mouse_mode_default_off() {
        let model = TerminalModel::new(80, 24);
        assert!(!model.mouse_mode());
    }

    #[test]
    fn terminal_model_mouse_mode_sgr_enabled() {
        let mut model = TerminalModel::new(80, 24);
        // Enable SGR mouse + click reporting.
        model.feed(b"\x1b[?1006h\x1b[?1002h");
        assert!(model.mouse_mode());
        assert!(model.sgr_mouse());
    }

    #[test]
    fn terminal_model_mouse_mode_sgr_only_not_tracking() {
        let mut model = TerminalModel::new(80, 24);
        // Enable SGR encoding only — no tracking mode.
        model.feed(b"\x1b[?1006h");
        assert!(!model.mouse_mode()); // SGR alone is not tracking.
        assert!(model.sgr_mouse());
    }

    #[test]
    fn terminal_model_mouse_mode_legacy_tracking() {
        let mut model = TerminalModel::new(80, 24);
        // Enable click tracking without SGR.
        model.feed(b"\x1b[?1000h");
        assert!(model.mouse_mode());
        assert!(!model.sgr_mouse());
    }

    #[test]
    fn terminal_model_alt_screen_default_off() {
        let model = TerminalModel::new(80, 24);
        assert!(!model.is_alt_screen());
    }

    #[test]
    fn terminal_model_alt_screen_enabled() {
        let mut model = TerminalModel::new(80, 24);
        model.feed(b"\x1b[?1049h");
        assert!(model.is_alt_screen());
    }

    #[test]
    fn terminal_model_scroll_display_up() {
        let mut model = TerminalModel::new(80, 5);
        for _ in 0..20 {
            model.feed(b"line\n");
        }
        assert_eq!(model.display_offset(), 0);
        model.scroll_display(3);
        assert_eq!(model.display_offset(), 3);
    }

    #[test]
    fn terminal_model_scroll_to_bottom() {
        let mut model = TerminalModel::new(80, 5);
        for _ in 0..20 {
            model.feed(b"line\n");
        }
        model.scroll_display(5);
        assert_eq!(model.display_offset(), 5);
        model.scroll_to_bottom();
        assert_eq!(model.display_offset(), 0);
    }

    /// PgUp in interactive mode scrolls history up, NOT forwarded to PTY.
    #[test]
    fn interactive_pgup_scrolls_scrollback() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            for _ in 0..50 {
                t.feed(b"line\n");
            }
        }
        let rows = app.terminal.as_ref().unwrap().rows() as usize;
        // Scroll to bottom first.
        app.terminal.as_mut().unwrap().scroll_to_bottom();
        // Press PgUp.
        app.handle_key(crossterm::event::KeyEvent {
            code: crossterm::event::KeyCode::PageUp,
            modifiers: crossterm::event::KeyModifiers::NONE,
            kind: crossterm::event::KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });
        let offset = app.terminal.as_ref().unwrap().display_offset();
        assert_eq!(offset, rows, "PgUp should scroll one screen up");

        // PgUp was NOT forwarded to PTY (no pending input).
        assert!(
            app.take_term_input().is_none(),
            "PgUp should not be forwarded to PTY"
        );
    }

    /// PgDn in interactive mode scrolls history down.
    #[test]
    fn interactive_pgdn_scrolls_scrollback() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            for _ in 0..30 {
                t.feed(b"line\n");
            }
        }
        // Scroll up first.
        app.terminal.as_mut().unwrap().scroll_display(10);
        // Press PgDn.
        app.handle_key(crossterm::event::KeyEvent {
            code: crossterm::event::KeyCode::PageDown,
            modifiers: crossterm::event::KeyModifiers::NONE,
            kind: crossterm::event::KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });
        let offset = app.terminal.as_ref().unwrap().display_offset();
        assert!(offset < 10, "PgDn should decrease the scroll offset");
    }

    #[test]
    fn push_term_input_appends() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.push_term_input(b"abc");
        app.push_term_input(b"def");
        let input = app.take_term_input().unwrap();
        assert_eq!(input, b"abcdef");
    }

    #[test]
    fn push_term_input_new_buffer() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.push_term_input(b"hello");
        assert_eq!(app.take_term_input().unwrap(), b"hello");
        assert!(app.take_term_input().is_none());
    }

    // --- Legacy mouse encoding tests ---

    #[test]
    fn interactive_legacy_mouse_forwarded() {
        let mut app = make_interactive_app();
        // Enable click tracking WITHOUT SGR (legacy mode 1000).
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1000h");
        }
        assert!(app.terminal.as_ref().unwrap().mouse_mode());
        assert!(!app.terminal.as_ref().unwrap().sgr_mouse());

        // Left click at (col=10, row=5) → x=11, y=4 (1-based).
        // Legacy: \x1b[M + (0+32), (10+32), (3+32) = \x1b[M \x20 \x2a \x23
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        // button=0+32=32, x=(11-1)+32=42, y=(4-1)+32=35
        assert_eq!(input, vec![0x1b, b'[', b'M', 32, 42, 35]);
    }

    #[test]
    fn interactive_legacy_mouse_release() {
        let mut app = make_interactive_app();
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1000h");
        }
        // Release → button 3 in legacy mode.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 5,
            row: 3,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        let input = app.take_term_input().unwrap();
        // button=3+32=35, x=(6-1)+32=37, y=(2-1)+32=33
        assert_eq!(input, vec![0x1b, b'[', b'M', 35, 37, 33]);
    }

    #[test]
    fn encode_legacy_mouse_right_click() {
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        // x=5, y=3 → x byte = 4+32=36, y byte = 2+32=34
        let result = encode_legacy_mouse(&m, 5, 3).unwrap();
        // button=2+32=34
        assert_eq!(result, vec![0x1b, b'[', b'M', 34, 36, 34]);
    }

    #[test]
    fn encode_legacy_mouse_scroll() {
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::empty(),
        };
        // x=1, y=1 → x byte = 0+32=32, y byte = 0+32=32
        let result = encode_legacy_mouse(&m, 1, 1).unwrap();
        // button=64+32=96
        assert_eq!(result, vec![0x1b, b'[', b'M', 96, 32, 32]);
    }

    #[test]
    fn sgr_only_without_tracking_uses_scrollback() {
        let mut app = make_interactive_app();
        // Enable SGR encoding only — no tracking mode.
        if let Some(t) = app.terminal.as_mut() {
            t.feed(b"\x1b[?1006h");
        }
        assert!(!app.terminal.as_ref().unwrap().mouse_mode());
        assert!(app.terminal.as_ref().unwrap().sgr_mouse());

        // Scroll up → should NOT be forwarded as SGR, should use scrollback.
        app.handle_mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::empty(),
        });
        // No pending term input — scroll was internal.
        assert!(app.pending_term_input.is_none());
    }

    // --- Scroll clamp edge cases ---

    #[test]
    fn clamp_scroll_zero_when_content_fits() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..10)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        // 10 lines fit in 24 → max_scroll = 0
        app.scroll = 5;
        app.clamp_scroll();
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn clamp_scroll_zero_height_no_panic() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 0, 80, 0); // height = 0
        app.scroll = 10;
        app.clamp_scroll(); // should not panic
        assert_eq!(app.scroll, 10); // early return, scroll unchanged
    }

    #[test]
    fn clamp_scroll_exact_fit() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24);
        app.layout_cache.lines = (0..24)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        // 24 lines in 24 height → max_scroll = 0
        app.scroll = 3;
        app.clamp_scroll();
        assert_eq!(app.scroll, 0);
    }

    /// At scroll = 0 (bottom) the scrollbar thumb must reach the end of the
    /// track. `ui::chat::scrollbar_content_len` is the production helper used
    /// by `render_chat_history`; calling it directly verifies that the formula
    /// matches the skip-at-bottom invariant.
    #[test]
    fn scrollbar_content_length_at_bottom() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 80, 24); // height=24
                                                 // 50 lines → visible_height=24, max_scroll = 50-24 = 26
        app.layout_cache.lines = (0..50)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        let visible_height = app.chat_area.height as usize;
        let total_lines = app.layout_cache.lines.len();

        // Production helper — the same function render_chat_history calls.
        let content_len = crate::ui::scrollbar_content_len(total_lines, visible_height);
        assert_eq!(content_len, 26);

        // At scroll = 0 (bottom), the skip equals content_len — thumb at end.
        app.scroll = 0;
        let skip = total_lines.saturating_sub(visible_height + app.scroll);
        assert_eq!(
            skip, content_len,
            "at bottom, skip should match scrollbar content_length"
        );

        // Edge: content fits in viewport → content_len = 0, scrollbar hidden.
        app.layout_cache.lines = (0..10)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        let short = crate::ui::scrollbar_content_len(app.layout_cache.lines.len(), visible_height);
        assert_eq!(short, 0, "content fits → no scrollable positions");

        // Edge: content exactly equals viewport → content_len = 0.
        app.layout_cache.lines = (0..visible_height)
            .map(|_| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw("test"),
                block_index: None,
                region: crate::ui::layout_cache::LineRegion::Spacer,
            })
            .collect();
        let exact = crate::ui::scrollbar_content_len(app.layout_cache.lines.len(), visible_height);
        assert_eq!(exact, 0, "exact fit → no scrollable positions");
    }

    // --- Hit test small terminal ---

    #[test]
    fn hit_test_tiny_terminal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.chat_area = Rect::new(0, 1, 40, 5);
        app.input_area = Rect::new(0, 6, 40, 1);
        app.status_bar_area = Rect::new(0, 0, 40, 1);
        app.help_bar_area = Rect::new(0, 7, 40, 1);
        // Populate chat lines so hit_test exercises the Chat branch, not ChatEmpty.
        app.layout_cache.lines = (0..3)
            .map(|i| crate::ui::layout_cache::RenderedLine {
                line: ratatui::text::Line::raw(format!("line {i}")),
                block_index: Some(i),
                region: crate::ui::layout_cache::LineRegion::Body,
            })
            .collect();
        // Click in chat area — should hit a real Chat zone, not ChatEmpty.
        let zone = app.hit_test(5, 3);
        assert!(matches!(zone, HitZone::Chat { .. }));
        // Click in input area
        let zone = app.hit_test(5, 6);
        assert!(matches!(zone, HitZone::Input));
    }

    #[test]
    fn interactive_ctrl_tab_switches_without_exiting() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.new_tab(); // now 2 sessions, active = 1
        let model = crate::terminal::TerminalModel::new(80, 24);
        app.enter_interactive(model);
        let before = app.active;

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL));

        assert_ne!(app.active, before, "Ctrl+Tab must switch tab");
        assert!(
            !app.take_toggle_interactive(),
            "Ctrl+Tab must NOT request interactive teardown"
        );
        assert!(
            app.take_term_input().is_none(),
            "Ctrl+Tab must not be forwarded to PTY"
        );
    }

    #[test]
    fn interactive_plain_key_still_goes_to_pty() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.new_tab();
        let model = crate::terminal::TerminalModel::new(80, 24);
        app.enter_interactive(model);
        let before = app.active;

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));

        assert_eq!(app.active, before, "plain key must not switch tab");
        assert_eq!(app.take_term_input().as_deref(), Some(&b"a"[..]));
    }

    #[test]
    fn interactive_ctrl_n_creates_new_tab_without_exiting() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        let model = crate::terminal::TerminalModel::new(80, 24);
        app.enter_interactive(model);
        assert_eq!(app.sessions.len(), 1);

        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));

        assert_eq!(app.sessions.len(), 2, "Ctrl+N must create a new tab");
        assert!(
            !app.take_toggle_interactive(),
            "Ctrl+N must NOT request interactive teardown"
        );
        assert!(
            app.take_term_input().is_none(),
            "Ctrl+N must not be forwarded to PTY"
        );
        // Old tab's terminal still alive in background.
        assert_eq!(app.sessions[0].mode, AppMode::Interactive);
        assert!(
            app.sessions[0].terminal.is_some(),
            "old tab terminal must persist"
        );
    }

    #[test]
    fn interactive_ctrl_w_closes_tab() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.new_tab(); // 2 sessions, active = 1
        let model = crate::terminal::TerminalModel::new(80, 24);
        app.enter_interactive(model);

        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));

        assert_eq!(app.sessions.len(), 1, "Ctrl+W must close the active tab");
        assert!(
            app.take_term_input().is_none(),
            "Ctrl+W must not be forwarded to PTY"
        );
    }

    #[test]
    fn hide_view_keeps_terminal_alive() {
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.hide_interactive_view();
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.terminal.is_some(), "terminal model must persist");
        assert_eq!(
            app.take_pending_cwd_sync(),
            vec![sid],
            "hide must queue OSC7/cwd sync for runner (#338)"
        );
        assert!(
            app.take_pending_cwd_sync().is_empty(),
            "take clears the queue"
        );
    }

    #[test]
    fn hide_view_queues_cwd_sync_once_per_session() {
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.hide_interactive_view();
        app.hide_interactive_view(); // mode already Normal — no second push
        app.show_interactive_view();
        app.hide_interactive_view();
        app.hide_interactive_view(); // still Interactive→Normal once; push again while queued
                                     // Two pushes from two Interactive→Normal transitions; take dedups.
        assert_eq!(app.take_pending_cwd_sync(), vec![sid]);
    }

    /// Showing a hidden terminal again queues the #493 cwd carry, once.
    #[test]
    fn show_view_queues_cwd_carry() {
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.show_interactive_view();
        assert!(
            app.take_pending_cwd_carry().is_empty(),
            "no terminal, nothing to carry"
        );
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.hide_interactive_view();
        app.show_interactive_view();
        app.hide_interactive_view();
        app.show_interactive_view();
        assert_eq!(app.take_pending_cwd_carry(), vec![sid]);
        assert!(
            app.take_pending_cwd_carry().is_empty(),
            "take clears the queue"
        );
    }

    #[test]
    fn status_target_reflects_cwd_after_sync() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.cwd = None;
        assert!(
            !app.status_target().contains('/'),
            "no pwd when unknown: {}",
            app.status_target()
        );
        app.cwd = Some("/tmp/filar-cwd-sync".into());
        assert!(
            app.status_target().contains("/tmp/filar-cwd-sync"),
            "status must show synced cwd: {}",
            app.status_target()
        );
    }

    #[test]
    fn show_view_restores_interactive() {
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.hide_interactive_view();
        app.show_interactive_view();
        assert_eq!(app.mode, AppMode::Interactive);
    }

    #[test]
    fn ctrl_t_in_normal_shows_hidden_terminal() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.hide_interactive_view();

        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));

        assert_eq!(
            app.mode,
            AppMode::Interactive,
            "Ctrl+T must show hidden terminal"
        );
        assert!(
            !app.take_toggle_interactive(),
            "must not request runner teardown"
        );
    }

    #[test]
    fn each_tab_preserves_its_own_terminal() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.new_tab(); // active = 1 (t1)

        // Give each tab a distinct terminal model.
        let _t0 = app.sessions[0].id;
        let _t1 = app.sessions[1].id;
        app.sessions[0].terminal = Some(crate::terminal::TerminalModel::new(80, 20));
        app.sessions[1].terminal = Some(crate::terminal::TerminalModel::new(80, 24));
        app.sessions[0].mode = AppMode::Interactive;
        app.sessions[1].mode = AppMode::Interactive;

        // Switch to tab 0.
        app.handle_key(KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(app.active, 0);

        // Verify tab 0's terminal is intact, tab 1's also alive.
        assert!(app.sessions[0].terminal.is_some());
        assert_eq!(app.sessions[0].mode, AppMode::Interactive);
        assert!(app.sessions[1].terminal.is_some());
        assert_eq!(app.sessions[1].mode, AppMode::Interactive);
    }

    #[test]
    fn closing_tab_signals_backend_teardown() {
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.new_tab(); // active = 1
        let sid = app.sessions[app.active].id;
        app.close_tab();
        let closed = app.take_closed_ids();
        assert!(
            closed.contains(&sid),
            "close_tab must signal SessionId for teardown"
        );
    }

    #[test]
    fn switching_to_tab_clears_new_output_marker() {
        let mut app = App::new("t0".into(), CommandConfirmMode::Always);
        app.new_tab(); // active = 1
        assert_eq!(app.active, 1, "tab 1 (index 1) should be active");
        app.sessions[0].has_new = true; // simulate background terminal output on tab 0
        app.sessions[1].has_new = true; // mark both so we can verify tab 1's survives
        app.switch_to_tab(1); // switch to tab 0 (1-based index)
        assert_eq!(app.active, 0, "should switch to tab 0");
        assert!(!app.sessions[0].has_new, "marker must clear on target tab");
        assert!(
            app.sessions[1].has_new,
            "marker on old active tab must survive"
        );
    }

    // ── Per-session executor tests ─────────────────────────────────────

    #[test]
    fn new_tab_signals_pending_local_executor() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let initial_sid = app.sessions[0].id;
        // The initial tab is NOT in pending_local_executors.
        assert!(
            !app.pending_local_executors.contains(&initial_sid),
            "initial tab must not request a local executor (it already has one)"
        );
        app.new_tab();
        let new_sid = app.sessions[1].id;
        assert!(
            app.pending_local_executors.contains(&new_sid),
            "new_tab must signal runner to create a LocalExecutor"
        );
        let pending = app.take_pending_local_executors();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], new_sid);
        assert!(app.pending_local_executors.is_empty());
    }

    #[test]
    fn new_tab_session_defaults_to_local_ssh_info() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.new_tab();
        assert!(
            app.sessions[0].ssh_info.is_none(),
            "initial session ssh_info should be None (local)"
        );
        assert!(
            app.sessions[1].ssh_info.is_none(),
            "new tab ssh_info must be None (always starts local)"
        );
    }

    #[test]
    fn new_tab_does_not_inherit_ssh_state() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        // Simulate session 0 getting SSH info.
        app.sessions[0].ssh_info = Some("root@10.0.0.5:22".into());
        app.new_tab();
        assert!(
            app.sessions[1].ssh_info.is_none(),
            "new tab must not inherit SSH info from another tab"
        );
    }

    #[test]
    fn take_pending_local_executors_clears_list() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.new_tab();
        app.new_tab();
        assert_eq!(app.pending_local_executors.len(), 2);
        let taken = app.take_pending_local_executors();
        assert_eq!(taken.len(), 2);
        assert!(app.pending_local_executors.is_empty());
    }

    // ── Tab label tests ────────────────────────────────────────────────

    #[test]
    fn tab_label_local_shows_target_name() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        // Session 0: target_name is the initial config name.
        assert_eq!(app.sessions[0].tab_label(0), "local");
        app.new_tab();
        // Session 1: target_name = "local-2" (set by new_tab).
        assert_eq!(app.sessions[1].tab_label(1), "local-2");
    }

    #[test]
    fn tab_label_ssh_strips_default_port() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("root@10.0.0.5:22".into());
        assert_eq!(app.sessions[0].tab_label(0), "root@10.0.0.5");
    }

    #[test]
    fn tab_label_ssh_keeps_nonstandard_port() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("root@10.0.0.5:2222".into());
        assert_eq!(app.sessions[0].tab_label(0), "root@10.0.0.5:2222");
    }

    #[test]
    fn tab_label_ssh_no_port_shows_as_is() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("admin@devbox".into());
        assert_eq!(app.sessions[0].tab_label(0), "admin@devbox");
    }

    fn kube_tab(cluster: &str, namespace: Option<&str>) -> KubeTabState {
        KubeTabState {
            target: filar_core::KubeCluster {
                name: cluster.into(),
                default_namespace: Some("default".into()),
                ..filar_core::KubeCluster::default()
            },
            namespace: namespace.map(str::to_owned),
            connection_id: 1,
            pod: None,
        }
    }

    #[test]
    fn a_cluster_tab_label_names_the_namespace() {
        let mut app = App::new("kind-filar-k8s".into(), CommandConfirmMode::Always);
        app.sessions[0].kube = Some(kube_tab("kind-filar-k8s", Some("filar-k8s")));
        assert_eq!(app.sessions[0].tab_label(0), "kind-filar-k8s/filar-k8s");
        // No namespace chosen: the cluster's default one.
        app.sessions[0].kube = Some(kube_tab("kind-filar-k8s", None));
        assert_eq!(app.sessions[0].tab_label(0), "kind-filar-k8s/default");
    }

    #[test]
    fn a_pod_tab_label_stays_the_pod() {
        let mut app = App::new("web-7f9c".into(), CommandConfirmMode::Always);
        let mut kube = kube_tab("prod-eu", Some("shop"));
        kube.pod = Some(KubePodTabState::pending(filar_core::PodRef {
            cluster: "prod-eu".into(),
            namespace: "shop".into(),
            pod: filar_core::PodSelector::Name("web-7f9c".into()),
            container: None,
        }));
        app.sessions[0].kube = Some(kube);
        assert_eq!(app.sessions[0].tab_label(0), "web-7f9c");
    }

    #[test]
    fn tabs_on_the_same_target_are_numbered_apart() {
        let mut app = App::new("kind-filar-k8s".into(), CommandConfirmMode::Always);
        for _ in 0..3 {
            app.new_tab();
        }
        for (i, ns) in ["filar-k8s", "filar-k8s", "kube-system", "filar-k8s"].iter().enumerate() {
            app.sessions[i].kube = Some(kube_tab("kind-filar-k8s", Some(ns)));
        }
        assert_eq!(
            app.tab_labels(),
            vec![
                "kind-filar-k8s/filar-k8s",
                "kind-filar-k8s/filar-k8s #2",
                "kind-filar-k8s/kube-system",
                "kind-filar-k8s/filar-k8s #3",
            ]
        );
    }

    #[test]
    fn local_and_ssh_labels_are_unchanged_by_the_tab_bar() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.new_tab();
        app.sessions[1].ssh_info = Some("root@10.0.0.5:22".into());
        assert_eq!(app.tab_labels(), vec!["local", "root@10.0.0.5"]);
    }

    #[test]
    fn a_long_tab_label_is_cut_by_display_width() {
        let mut app = App::new("x".into(), CommandConfirmMode::Always);
        app.sessions[0].kube = Some(kube_tab(
            "arn:aws:eks:eu-central-1:123456789012:cluster/production",
            Some("payments"),
        ));
        let label = &app.tab_labels()[0];
        assert!(label.ends_with('\u{2026}'), "{label}");
        assert_eq!(unicode_width::UnicodeWidthStr::width(label.as_str()), MAX_TAB_LABEL_WIDTH);
        assert_eq!(truncate_label("кластер/ns", 32), "кластер/ns");
        assert_eq!(unicode_width::UnicodeWidthStr::width(truncate_label("集群集群集群", 7).as_str()), 7);
    }

    // ── Help overlay tests ────────────────────────────────────────────

    #[test]
    fn help_overlay_defaults_to_hidden() {
        let app = App::new("test".into(), CommandConfirmMode::Always);
        assert!(!app.help_overlay_visible);
    }

    #[test]
    fn toggle_help_overlay_flips_visibility() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.toggle_help_overlay();
        assert!(app.help_overlay_visible);
        app.toggle_help_overlay();
        assert!(!app.help_overlay_visible);
    }

    #[test]
    fn f1_toggles_help_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let f1 = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(1),
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(f1);
        assert!(app.help_overlay_visible, "F1 must open help overlay");
        app.handle_key(f1);
        assert!(!app.help_overlay_visible, "F1 must close help overlay");
    }

    #[test]
    fn esc_closes_help_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let f1 = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(1),
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(f1);
        assert!(app.help_overlay_visible);
        let esc = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(esc);
        assert!(!app.help_overlay_visible, "Esc must close help overlay");
    }

    #[test]
    fn help_overlay_blocks_other_keys() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let f1 = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(1),
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(f1);
        assert!(app.help_overlay_visible);
        // Type a character — should NOT reach the input field.
        let a = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('a'),
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(a);
        assert!(
            app.input.is_empty(),
            "input must stay empty when overlay is open"
        );
    }

    #[test]
    fn help_overlay_blocks_mouse() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_overlay_visible = true;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let m = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        app.handle_mouse(m);
        // No assertion needed other than no panic — mouse event is consumed.
    }

    #[test]
    fn help_overlay_opening_resets_scroll_to_zero() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_scroll = 5;
        app.toggle_help_overlay();
        assert!(app.help_overlay_visible);
        assert_eq!(app.help_scroll, 0, "opening overlay must reset scroll");
    }

    #[test]
    fn help_overlay_pgdn_increases_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_overlay_visible = true;
        let pgdn = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageDown,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(pgdn);
        assert_eq!(app.help_scroll, 1);
        app.handle_key(pgdn);
        assert_eq!(app.help_scroll, 2);
    }

    #[test]
    fn help_overlay_pgup_decreases_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_overlay_visible = true;
        app.help_scroll = 5;
        let pgup = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageUp,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(pgup);
        assert_eq!(app.help_scroll, 4);
    }

    #[test]
    fn help_overlay_scroll_saturates_at_zero() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_overlay_visible = true;
        app.help_scroll = 1;
        let pgup = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageUp,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(pgup);
        app.handle_key(pgup);
        assert_eq!(app.help_scroll, 0, "scroll must saturate at 0");
    }

    #[test]
    fn help_overlay_home_resets_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_overlay_visible = true;
        app.help_scroll = 10;
        let home = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Home,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(home);
        assert_eq!(app.help_scroll, 0);
    }

    #[test]
    fn help_overlay_arrow_keys_scroll() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.help_overlay_visible = true;
        let down = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(down);
        assert_eq!(app.help_scroll, 1);
        let up = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Up,
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(up);
        assert_eq!(app.help_scroll, 0);
    }

    #[test]
    fn help_overlay_scroll_clamp_formula() {
        let clamp = |scroll: usize, total: usize, visible: usize| -> usize {
            let max = total.saturating_sub(visible);
            scroll.min(max)
        };
        assert_eq!(clamp(0, 30, 20), 0);
        assert_eq!(clamp(5, 30, 20), 5);
        assert_eq!(clamp(15, 30, 20), 10, "15 clamped to max 10");
        assert_eq!(clamp(0, 10, 20), 0, "total < visible, max = 0");
    }

    // ── Paste tests ───────────────────────────────────────────────────

    /// #494: a paste into the terminal goes to the PTY input — plain while
    /// the shell has not enabled bracketed paste, wrapped once it has.
    #[test]
    fn paste_to_terminal_follows_the_shells_bracketed_paste_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.paste_to_terminal("ls\npwd");
        assert_eq!(app.take_term_input().unwrap(), b"ls\rpwd");

        // The shell turns on DECSET 2004 (bash/zsh readline do this).
        app.terminal.as_mut().unwrap().feed(b"\x1b[?2004h");
        app.paste_to_terminal("ls\npwd");
        assert_eq!(app.take_term_input().unwrap(), b"\x1b[200~ls\rpwd\x1b[201~");

        app.paste_to_terminal("");
        assert!(app.take_term_input().is_none(), "empty paste sends nothing");
    }

    #[test]
    fn paste_inserts_at_cursor_in_normal_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "hello".into();
        app.cursor_pos = 2; // between 'e' and 'l'
        app.paste_text("XYZ");
        assert_eq!(app.input, "heXYZllo");
        assert_eq!(app.cursor_pos, 5); // moved after inserted text
    }

    #[test]
    fn paste_mid_utf8_uses_char_index_not_bytes() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        // "привет" is 6 chars / 12 bytes; cursor before 'и' (char index 2).
        app.input = "привет".into();
        app.cursor_pos = 2;
        app.paste_text("XY");
        assert_eq!(app.input, "прXYивет");
        assert_eq!(app.cursor_pos, 4);
    }

    #[test]
    fn paste_into_cyrillic_prefix_advances_by_char_count() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "абв".into();
        app.cursor_pos = 3; // end
        app.paste_text("гдеж");
        assert_eq!(app.input, "абвгдеж");
        assert_eq!(app.cursor_pos, 7);
    }

    #[test]
    fn paste_long_multiline_utf8_no_panic() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "начало конец".into();
        app.cursor_pos = 7; // after space, before "конец"
        let blob = "раз\nдва\r\nтри ".repeat(40);
        app.paste_text(&blob);
        assert!(app.input.starts_with("начало "));
        assert!(app.input.ends_with("конец"));
        assert!(!app.input.contains('\n'));
        assert!(!app.input.contains('\r'));
        assert_eq!(
            app.cursor_pos,
            7 + blob
                .chars()
                .filter(|c| *c != '\r')
                .map(|c| if c == '\n' { ' ' } else { c })
                .count()
        );
    }

    #[test]
    fn paste_replaces_newlines_with_space() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.paste_text("line1\nline2");
        assert_eq!(app.input, "line1 line2");
    }

    #[test]
    fn paste_empty_string_is_noop() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "hello".into();
        app.paste_text("");
        assert_eq!(app.input, "hello");
    }

    #[test]
    fn paste_in_password_mode_does_not_enter_history() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::PasswordInput;
        assert!(app.input_history().is_empty());
        app.paste_text("s3cret");
        assert!(!app.input.is_empty(), "input should receive pasted text");
        assert!(
            app.input_history().is_empty(),
            "history must NOT contain password"
        );
    }

    #[test]
    fn paste_in_thinking_mode_is_noop() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.mode = AppMode::Thinking;
        app.input = "before".into();
        app.paste_text("pasted");
        assert_eq!(app.input, "before", "paste must be no-op in Thinking mode");
    }

    // ── Path picker tests (#344) ──────────────────────────────────────

    #[test]
    fn slash_at_path_token_start_queues_file_picker() {
        // In an empty line `/` opens the command palette (#725); a path
        // token inside text still opens the picker.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "cat ".into();
        app.cursor_pos = 4;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('/'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(
            app.input, "cat ",
            "slash must not be inserted when picker opens"
        );
        assert_eq!(
            app.pending_path_picker,
            Some(crate::path_picker::PathPickerKind::File)
        );
    }

    #[test]
    fn slash_mid_token_inserts_normally() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "foo".into();
        app.cursor_pos = 3;
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('/'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.input, "foo/");
        assert!(app.pending_path_picker.is_none());
    }

    fn press_and_open(app: &mut App, c: char) {
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::NONE,
        ));
        // What the runner does after every key: open a queued picker.
        if let Some(kind) = app.take_pending_path_picker() {
            app.open_path_picker(kind);
        }
    }

    #[test]
    fn double_slash_types_a_literal_slash() {
        // At a path token in text (#725: in an empty line `/` is the command
        // palette, where `//` is literal too — `slash_palette` tests).
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "cat ".into();
        app.cursor_pos = 4;
        press_and_open(&mut app, '/');
        assert!(app.path_picker_visible, "first `/` opens the picker");
        press_and_open(&mut app, '/');
        assert_eq!(app.input, "cat /");
        assert_eq!(app.cursor_pos, 5);
        assert!(!app.path_picker_visible, "second `/` closes the picker");
        assert!(app.pending_path_picker.is_none());
    }

    #[test]
    fn double_slash_after_a_space_lands_at_the_cursor() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for c in "ls ".chars() {
            press_and_open(&mut app, c);
        }
        press_and_open(&mut app, '/');
        press_and_open(&mut app, '/');
        assert_eq!(app.input, "ls /");
        assert_eq!(app.cursor_pos, 4);
        assert!(!app.path_picker_visible);
    }

    #[test]
    fn double_slash_then_a_path_reads_as_typed() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for c in "//var/log".chars() {
            press_and_open(&mut app, c);
        }
        assert_eq!(app.input, "/var/log");
        assert!(!app.path_picker_visible);
    }

    #[test]
    fn slash_in_a_hotkey_opened_picker_is_literal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('F'),
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::SHIFT,
        ));
        let kind = app
            .take_pending_path_picker()
            .expect("Ctrl+Shift+F queues the picker");
        app.open_path_picker(kind);
        press_and_open(&mut app, '/');
        assert_eq!(app.input, "/");
        assert!(!app.path_picker_visible);
    }

    #[test]
    fn slash_while_the_picker_is_loading_is_literal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "cat ".into();
        app.cursor_pos = 4;
        press_and_open(&mut app, '/');
        assert!(app.path_picker_loading, "a fresh picker is still loading");
        press_and_open(&mut app, '/');
        assert_eq!(app.input, "cat /");
        assert!(!app.path_picker_visible);
        assert!(!app.path_picker_loading);
        // The runner applies a listing only to a visible picker, so a late
        // result cannot bring the overlay back.
        assert!(app.take_pending_path_picker().is_none());
    }

    #[test]
    fn slash_with_the_picker_queued_but_not_open_is_literal() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let slash = || {
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('/'),
                crossterm::event::KeyModifiers::NONE,
            )
        };
        app.handle_key(slash());
        app.handle_key(slash());
        assert_eq!(app.input, "/");
        assert!(app.pending_path_picker.is_none());
        assert!(!app.path_picker_visible);
    }

    #[test]
    fn a_literal_slash_ends_history_browsing() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input_history.push("ls".into());
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Up,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.input, "ls");
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('F'),
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::SHIFT,
        ));
        let kind = app
            .take_pending_path_picker()
            .expect("Ctrl+Shift+F queues the picker");
        app.open_path_picker(kind);
        press_and_open(&mut app, '/');
        assert_eq!(app.input, "ls/");
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.input, "ls/", "Down must not restore the line over the edit");
    }

    #[test]
    fn esc_still_closes_the_picker_without_a_slash() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        press_and_open(&mut app, '/');
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.input, "");
        assert!(!app.path_picker_visible);
    }

    #[test]
    fn ctrl_shift_f_queues_file_picker() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('F'),
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::SHIFT,
        ));
        assert_eq!(
            app.pending_path_picker,
            Some(crate::path_picker::PathPickerKind::File)
        );
    }

    #[test]
    fn ctrl_shift_d_queues_folder_picker() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('D'),
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::SHIFT,
        ));
        assert_eq!(
            app.pending_path_picker,
            Some(crate::path_picker::PathPickerKind::Folder)
        );
    }

    #[test]
    fn open_path_picker_sets_remote_root() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("root@host:22".into());
        // A remote session has no known cwd until OSC 7 / the #313 sync
        // reports one — `runner.rs` clears it whenever a session goes remote.
        // Without this the test inherits the process cwd, which passes on
        // Windows only because `D:\...` fails the `starts_with('/')` filter in
        // `initial_picker_dir` (#370).
        app.sessions[0].cwd = None;
        app.open_path_picker(crate::path_picker::PathPickerKind::File);
        assert!(app.path_picker_visible);
        assert_eq!(app.path_picker_dir, "/");
        assert!(app.path_picker_loading);
        assert_eq!(app.path_picker_load_token, 1);
    }

    #[test]
    fn path_picker_enter_home_from_root_uses_posix() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("root@host:22".into());
        // Remote session: cwd unknown until synced (see #370).
        app.sessions[0].cwd = None;
        app.open_path_picker(crate::path_picker::PathPickerKind::File);
        assert_eq!(app.path_picker_dir, "/");
        assert!(app.path_picker_remote);
        app.path_picker_loading = false;
        app.apply_path_picker_load(
            vec![crate::path_picker::PathEntry {
                name: "home".into(),
                is_dir: true,
            }],
            false,
            None,
        );
        // Skip `..` if present — select `home`.
        app.path_picker_index = app
            .path_picker_entries
            .iter()
            .position(|e| e.name == "home")
            .expect("home entry");
        app.path_picker_activate();
        assert_eq!(
            app.path_picker_dir, "/home",
            "SSH navigate must use POSIX join on Windows client"
        );
    }

    #[test]
    fn path_picker_file_select_inserts_absolute_path() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.path_picker_visible = true;
        app.path_picker_remote = true;
        app.path_picker_kind = crate::path_picker::PathPickerKind::File;
        app.path_picker_dir = "/etc".into();
        app.path_picker_entries = vec![crate::path_picker::PathEntry {
            name: "hosts".into(),
            is_dir: false,
        }];
        app.path_picker_activate();
        assert!(!app.path_picker_visible);
        assert_eq!(app.input, "/etc/hosts ");
    }

    /// A picker showing `dir` with a `..`, a folder and a file (#483).
    fn picker_at(dir: &str, remote: bool, kind: crate::path_picker::PathPickerKind) -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.path_picker_visible = true;
        app.path_picker_remote = remote;
        app.path_picker_kind = kind;
        app.path_picker_dir = dir.into();
        app.path_picker_entries = vec![
            crate::path_picker::PathEntry {
                name: "..".into(),
                is_dir: true,
            },
            crate::path_picker::PathEntry {
                name: "my logs".into(),
                is_dir: true,
            },
            crate::path_picker::PathEntry {
                name: "hosts".into(),
                is_dir: false,
            },
        ];
        app
    }

    fn press(app: &mut App, c: char) {
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    #[test]
    fn a_picks_the_highlighted_folder_over_ssh_and_locally() {
        // SSH: POSIX join, quoted for the space (#359).
        let mut app = picker_at("/var", true, crate::path_picker::PathPickerKind::File);
        app.path_picker_index = 1;
        press(&mut app, 'a');
        assert!(!app.path_picker_visible, "a closes the picker");
        assert_eq!(app.input, "'/var/my logs' ");

        // Local, Russian layout: ф is a.
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        let mut app = picker_at(&dir, false, crate::path_picker::PathPickerKind::File);
        app.path_picker_index = 1;
        press(&mut app, 'ф');
        let expected = crate::path_picker::format_path_for_input(&crate::path_picker::join_path(
            &dir, "my logs", false,
        ));
        assert_eq!(app.input.trim_end(), expected.trim_end());
    }

    #[test]
    fn a_on_a_file_does_nothing() {
        let mut app = picker_at("/etc", true, crate::path_picker::PathPickerKind::File);
        app.path_picker_index = 2;
        press(&mut app, 'A');
        assert!(app.path_picker_visible, "files are picked with Enter");
        assert!(app.input.is_empty());
    }

    #[test]
    fn a_on_dotdot_picks_the_folder_being_shown() {
        let mut app = picker_at("/srv/app", true, crate::path_picker::PathPickerKind::File);
        app.path_picker_index = 0;
        press(&mut app, 'a');
        assert!(!app.path_picker_visible);
        assert_eq!(app.input, "/srv/app ");
    }

    #[test]
    fn enter_opens_a_folder_in_both_pickers() {
        for kind in [
            crate::path_picker::PathPickerKind::File,
            crate::path_picker::PathPickerKind::Folder,
        ] {
            let mut app = picker_at("/var", true, kind);
            app.path_picker_index = 1;
            app.handle_key(key_event(crossterm::event::KeyCode::Enter));
            assert!(
                app.path_picker_visible,
                "{kind:?}: Enter goes in, not picks"
            );
            assert_eq!(app.path_picker_dir, "/var/my logs", "{kind:?}");
            assert!(app.input.is_empty(), "{kind:?}");
        }
        // Enter on a file still inserts it in the file picker.
        let mut app = picker_at("/etc", true, crate::path_picker::PathPickerKind::File);
        app.path_picker_index = 2;
        app.handle_key(key_event(crossterm::event::KeyCode::Enter));
        assert_eq!(app.input, "/etc/hosts ");
    }

    #[test]
    fn path_picker_esc_cancels() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.open_path_picker(crate::path_picker::PathPickerKind::Folder);
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(!app.path_picker_visible);
    }

    #[test]
    fn insert_path_at_cursor_quotes_spaces_and_adds_trailing_space() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.insert_path_at_cursor(std::path::Path::new("/tmp/my dir"));
        assert_eq!(app.input, "'/tmp/my dir' ");
        app.input.clear();
        app.cursor_pos = 0;
        app.insert_path_at_cursor(std::path::Path::new("/tmp/a"));
        assert_eq!(app.input, "/tmp/a ");
    }

    #[test]
    fn take_pending_path_picker_clears_queue() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.pending_path_picker = Some(crate::path_picker::PathPickerKind::Folder);
        assert_eq!(
            app.take_pending_path_picker(),
            Some(crate::path_picker::PathPickerKind::Folder)
        );
        assert!(app.pending_path_picker.is_none());
    }

    #[test]
    fn ctrl_l_cycles_llm_profiles() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![
            filar_core::LlmProfile {
                name: "glm".into(),
                model: "g".into(),
                api_base_url: "u".into(),
                max_tokens: 4096,
                key_env: "k1".into(),
                temperature: None,
                top_p: None,
                extra_body: None,
                compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
            },
            filar_core::LlmProfile {
                name: "ds".into(),
                model: "d".into(),
                api_base_url: "u".into(),
                max_tokens: 4096,
                key_env: "k2".into(),
                temperature: None,
                top_p: None,
                extra_body: None,
                compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
            },
        ];
        app.default_profile_name = "glm".into();

        // First Ctrl+L with None profile → jumps to default.
        let ctrl_l = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('l'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        app.handle_key(ctrl_l);
        assert_eq!(app.llm_profile.as_deref(), Some("glm"));

        // Second → next profile.
        app.handle_key(ctrl_l);
        assert_eq!(app.llm_profile.as_deref(), Some("ds"));

        // Third → wrap to first.
        app.handle_key(ctrl_l);
        assert_eq!(app.llm_profile.as_deref(), Some("glm"));
    }

    #[test]
    fn token_counter_increments_on_enter() {
        // Enter no longer counts tokens — token counters come from
        // real API usage (AgentEvent::TokenUsage).
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.input = "hello world".into();
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(
            app.tokens_in, 0,
            "tokens_in unchanged until API returns usage"
        );
        assert_eq!(app.tokens_out, 0);
    }

    #[test]
    fn token_counter_is_per_session() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 10,
                tokens_out: 20,
                cost: None,
                model: None,
                arbiter: false,
            },
        });
        assert_eq!(app.sessions[0].tokens_in, 10);
        app.new_tab();
        app.switch_to_tab(1); // back to session 0
        assert_eq!(app.active, 0);
        // Session 1 must still be at zero.
        assert_eq!(app.sessions[1].tokens_in, 0);
    }

    #[test]
    fn cost_accumulates_across_profile_switches() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.active_session_mut().llm_profile = Some("glm".into());
        app.active_session_mut().pending_llm_profile = Some("glm".into());
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 100,
                tokens_out: 200,
                cost: Some(0.0015),
                model: None,
                arbiter: false,
            },
        });
        assert_eq!(app.sessions[0].tokens_in, 100);
        assert!((app.sessions[0].cost_usd.unwrap() - 0.0015).abs() < 0.0001);
        assert_eq!(app.sessions[0].per_profile["glm"].tokens_in, 100);
        assert_eq!(app.sessions[0].per_profile["glm"].tokens_out, 200);
        app.active_session_mut().llm_profile = Some("deepseek".into());
        app.active_session_mut().pending_llm_profile = Some("deepseek".into());
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 50,
                tokens_out: 100,
                cost: Some(0.0030),
                model: Some("cohere/command-r".into()),
                arbiter: false,
            },
        });
        assert_eq!(app.sessions[0].tokens_in, 150);
        assert!((app.sessions[0].cost_usd.unwrap() - 0.0045).abs() < 0.0001);
        assert_eq!(app.sessions[0].per_profile["glm"].tokens_in, 100);
        assert_eq!(app.sessions[0].per_profile["deepseek"].tokens_in, 50);
        assert_eq!(
            app.sessions[0].last_served_model.as_deref(),
            Some("cohere/command-r")
        );
    }

    #[test]
    fn last_prompt_tokens_tracks_the_last_request_not_the_running_total() {
        // The compaction trigger must read the size of the context that was
        // actually sent. `tokens_in` accumulates and would cross any threshold
        // long before the context itself does.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        for used in [30_000u64, 45_000, 20_000] {
            app.handle_agent_event(TuiEvent::Agent {
                session_id: sid,
                event: filar_agent::AgentEvent::TokenUsage {
                    tokens_in: used,
                    tokens_out: 100,
                    cost: None,
                    model: None,
                    arbiter: false,
                },
            });
        }
        assert_eq!(
            app.sessions[0].tokens_in, 95_000,
            "the running total still accumulates"
        );
        assert_eq!(
            app.sessions[0].last_prompt_tokens,
            Some(20_000),
            "the trigger reads the most recent request only"
        );
        assert!(
            !filar_core::should_compact(app.sessions[0].last_prompt_tokens, 50_000),
            "must not fire: the real context is 20k, not the 95k total"
        );
    }

    #[test]
    fn arbiter_usage_does_not_move_the_compaction_trigger() {
        // The arbiter sends its own short prompt, not the session history.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id: sid,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 40_000,
                tokens_out: 100,
                cost: None,
                model: None,
                arbiter: false,
            },
        });
        app.handle_agent_event(TuiEvent::Agent {
            session_id: sid,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 800,
                tokens_out: 20,
                cost: None,
                model: None,
                arbiter: true,
            },
        });
        assert_eq!(app.sessions[0].last_prompt_tokens, Some(40_000));
        assert_eq!(
            app.sessions[0].arbiter_tokens_in, 800,
            "arbiter usage is still counted"
        );
    }

    #[test]
    fn usage_without_prompt_tokens_leaves_the_context_size_unknown() {
        // A provider may report usage with no `prompt_tokens`, which arrives
        // here as a zero. That is not a measurement of anything.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id: sid,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 0,
                tokens_out: 50,
                cost: None,
                model: None,
                arbiter: false,
            },
        });
        assert_eq!(app.sessions[0].last_prompt_tokens, None);
    }

    #[test]
    fn context_notice_fires_once_per_crossing_and_leaves_history_alone() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "g".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: 50_000,
        }];
        app.llm_profile = Some("glm".into());
        app.default_profile_name = "glm".into();
        app.active_session_mut().last_prompt_tokens = Some(60_000);

        let before = app.active_session().messages.len();
        app.begin_agent_request("one".into());
        let after_first = app.active_session().messages.len();
        assert_eq!(after_first, before + 1, "one notice is pushed");
        assert!(matches!(
            app.active_session().messages.last(),
            Some(ChatBlock::System(s)) if s.contains("60000") && s.contains("50000")
        ));

        app.begin_agent_request("two".into());
        assert_eq!(
            app.active_session().messages.len(),
            after_first,
            "the notice must not repeat on every request"
        );

        // Back under the threshold: the notice is armed again.
        app.active_session_mut().last_prompt_tokens = Some(1_000);
        app.begin_agent_request("three".into());
        assert!(!app.active_session().context_full_notice_shown);
        app.active_session_mut().last_prompt_tokens = Some(60_000);
        app.begin_agent_request("four".into());
        assert_eq!(app.active_session().messages.len(), after_first + 1);
    }

    #[test]
    fn manual_compaction_works_even_when_the_threshold_is_disabled() {
        // Ctrl+K is the user's own decision, so it must not depend on
        // `compact_at_tokens` — including the `0` that turns automatic
        // compaction off entirely.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "g".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: 0,
        }];
        app.llm_profile = Some("glm".into());
        app.default_profile_name = "glm".into();
        // No usage reported at all: the automatic path cannot fire.
        app.active_session_mut().last_prompt_tokens = None;

        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
            app.push_message(ChatBlock::Agent(format!("a{i}")));
        }

        app.request_manual_compaction();
        let boundary = app.active_session().pending_compaction;
        assert!(
            matches!(boundary, Some(n) if n > 0),
            "manual compaction must arm regardless of the threshold, got {boundary:?}"
        );
        assert!(matches!(
            app.active_session().messages.last(),
            Some(ChatBlock::System(s)) if s.contains("on request")
        ));
    }

    #[test]
    fn manual_compaction_on_a_short_history_says_so_instead_of_arming() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.push_message(ChatBlock::User("only turn".into()));

        app.request_manual_compaction();
        assert_eq!(app.active_session().pending_compaction, None);
        assert!(matches!(
            app.active_session().messages.last(),
            Some(ChatBlock::System(s)) if s.contains("Nothing to compact")
        ));
    }

    #[test]
    fn manual_compaction_is_refused_while_the_agent_is_working() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
            app.push_message(ChatBlock::Agent(format!("a{i}")));
        }
        app.agent_running = true;

        app.request_manual_compaction();
        assert_eq!(app.active_session().pending_compaction, None);
    }

    #[test]
    fn applying_a_summary_replaces_the_head_and_keeps_the_tail() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
            app.push_message(ChatBlock::Agent(format!("a{i}")));
        }
        let before = app.active_session().messages.clone();
        let boundary = filar_core::compaction_boundary(&before, filar_core::DEFAULT_KEEP_TURNS);
        assert!(boundary > 0, "fixture must have something to compact");
        app.active_session_mut().pending_compaction = Some(boundary);

        app.apply_compaction(boundary, "earlier turns, briefly".into());

        let after = app.active_session().messages.clone();
        assert!(matches!(
            &after[0],
            ChatBlock::Summary { text, replaced_blocks }
                if text == "earlier turns, briefly" && *replaced_blocks == boundary
        ));
        // Tail preserved verbatim; the trailing System line is the report.
        let kept = &after[1..after.len() - 1];
        let original_tail = &before[boundary..];
        assert_eq!(
            format!("{kept:?}"),
            format!("{original_tail:?}"),
            "the tail must not be rewritten"
        );
        assert_eq!(app.active_session().pending_compaction, None);
    }

    #[test]
    fn applying_a_summary_clears_the_pre_compaction_measurement() {
        // The stored figure describes the context that was folded away: the
        // status bar must show "not measured yet" until the next response
        // measures the compacted history (#399).
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
            app.push_message(ChatBlock::Agent(format!("a{i}")));
        }
        let boundary = filar_core::compaction_boundary(
            &app.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        assert!(boundary > 0, "fixture must have something to compact");
        app.active_session_mut().pending_compaction = Some(boundary);
        app.active_session_mut().last_prompt_tokens = Some(250_000);

        app.apply_compaction(boundary, "earlier turns, briefly".into());

        assert_eq!(
            app.active_session().last_prompt_tokens,
            None,
            "the pre-compaction figure must not survive the fold"
        );
    }

    #[test]
    fn a_failed_summary_leaves_the_history_untouched() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
        }
        app.active_session_mut().pending_compaction = Some(4);
        let before = app.active_session().messages.len();

        app.report_compaction_failure("rate limited".into());

        assert_eq!(app.active_session().pending_compaction, None);
        assert_eq!(
            app.active_session().messages.len(),
            before + 1,
            "only the failure notice is added"
        );
        assert!(matches!(
            app.active_session().messages.last(),
            Some(ChatBlock::System(s)) if s.contains("rate limited")
        ));
    }

    #[test]
    fn a_stale_boundary_is_ignored_rather_than_cutting_the_wrong_place() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.push_message(ChatBlock::User("one".into()));
        let before = app.active_session().messages.len();
        app.active_session_mut().pending_compaction = Some(99);
        app.active_session_mut().last_prompt_tokens = Some(250_000);

        app.apply_compaction(99, "summary of a history that no longer exists".into());

        assert_eq!(app.active_session().messages.len(), before);
        assert_eq!(app.active_session().pending_compaction, None);
        assert_eq!(
            app.active_session().last_prompt_tokens,
            Some(250_000),
            "a discarded result must not clear the measurement"
        );
    }

    #[test]
    fn a_summary_that_arrives_after_a_cancel_is_discarded() {
        // The user pressed Ctrl+C while the summary was being produced, or
        // restored a session: the result was made from a history that is no
        // longer there, and applying it would silently drop turns.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
            app.push_message(ChatBlock::Agent(format!("a{i}")));
        }
        let boundary = filar_core::compaction_boundary(
            &app.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        app.active_session_mut().pending_compaction = Some(boundary);
        // Cancellation clears what the session is waiting for.
        app.active_session_mut().pending_compaction = None;
        let before = app.active_session().messages.len();

        app.apply_compaction(boundary, "summary of a cancelled run".into());

        assert_eq!(
            app.active_session().messages.len(),
            before,
            "a result nobody is waiting for must not touch the history"
        );
        assert!(!app
            .active_session()
            .messages
            .iter()
            .any(|m| matches!(m, ChatBlock::Summary { .. })));
    }

    #[test]
    fn compaction_rearms_the_threshold_for_the_next_crossing() {
        // The notice flag records one crossing. If a compaction that failed to
        // bring the context back under the threshold left it set, compaction
        // would never fire again for the rest of the session.
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        for i in 0..8 {
            app.push_message(ChatBlock::User(format!("q{i}")));
            app.push_message(ChatBlock::Agent(format!("a{i}")));
        }
        let boundary = filar_core::compaction_boundary(
            &app.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        app.active_session_mut().pending_compaction = Some(boundary);
        app.active_session_mut().context_full_notice_shown = true;

        app.apply_compaction(boundary, "brief".into());

        assert!(
            !app.active_session().context_full_notice_shown,
            "the next crossing must be able to arm compaction again"
        );
    }

    #[test]
    fn zero_threshold_profile_never_reports() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "g".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: 0,
        }];
        app.llm_profile = Some("glm".into());
        app.default_profile_name = "glm".into();
        app.active_session_mut().last_prompt_tokens = Some(u64::MAX);

        let before = app.active_session().messages.len();
        app.begin_agent_request("hello".into());
        assert_eq!(app.active_session().messages.len(), before);
    }

    /// An app with `profile` at `threshold` and a history long enough to have
    /// a compactable head.
    fn app_over_threshold(threshold: u64, used: u64) -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "p".into(),
            model: "m".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: threshold,
        }];
        app.default_profile_name = "p".into();
        for i in 0..20 {
            app.push_message(ChatBlock::User(format!("turn {i}")));
            app.push_message(ChatBlock::Agent(format!("reply {i}")));
        }
        app.active_session_mut().last_prompt_tokens = Some(used);
        app
    }

    #[test]
    fn a_second_compaction_is_not_attempted_when_the_first_did_not_help() {
        // After a compaction the history is a summary plus the verbatim tail.
        // If that is still over the threshold, folding again cannot shrink it,
        // so a second attempt would spend a summary request and a wait to
        // achieve nothing (#378).
        let mut app = app_over_threshold(1_000, 5_000);

        app.report_context_fill("p");
        let boundary = app.active_session().pending_compaction.expect("first arms");

        app.apply_compaction(boundary, "A real summary of the earlier turns here.".into());
        assert!(app.active_session().compacted_without_relief);

        // Still over the threshold on the next request.
        app.active_session_mut().last_prompt_tokens = Some(5_000);
        app.report_context_fill("p");

        assert_eq!(
            app.active_session().pending_compaction,
            None,
            "compaction must not be armed a second time in a row"
        );
        assert!(
            matches!(app.active_session().messages.last(),
                Some(ChatBlock::System(s)) if s.contains("cannot be") && s.contains("new session")),
            "the user must be told, got {:?}",
            app.active_session().messages.last()
        );

        // And the notice is not repeated on every following turn.
        let after_notice = app.active_session().messages.len();
        app.report_context_fill("p");
        assert_eq!(app.active_session().messages.len(), after_notice);
        assert_eq!(app.active_session().pending_compaction, None);
    }

    fn summary_usage(prompt: u64, completion: u64, cost: Option<f64>) -> filar_agent::TokenUsage {
        filar_agent::TokenUsage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            total_tokens: Some(prompt + completion),
            cost,
        }
    }

    /// An app armed for compaction with `p` as the profile the request was
    /// sent under, which is what the summary's usage must be attributed to.
    fn app_awaiting_summary() -> (App, SessionId, usize) {
        let mut app = app_over_threshold(1_000, 5_000);
        let sid = app.active_session().id;
        app.active_session_mut().pending_llm_profile = Some("p".into());
        app.report_context_fill("p");
        let boundary = app
            .active_session()
            .pending_compaction
            .expect("compaction armed");
        (app, sid, boundary)
    }

    #[test]
    fn summary_usage_is_counted_once_in_the_session_and_the_profile() {
        // The summarising call is a real request the user pays for, and its
        // cost was going nowhere: the session's reported total was short by
        // every summary it had ever produced (#387).
        let (mut app, sid, boundary) = app_awaiting_summary();
        let before_in = app.active_session().tokens_in;
        let before_out = app.active_session().tokens_out;

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: Some(summary_usage(9_000, 120, Some(0.25))),
            profile: "p".into(),
            epoch,
        });

        assert_eq!(app.active_session().tokens_in, before_in + 9_000);
        assert_eq!(app.active_session().tokens_out, before_out + 120);
        assert_eq!(app.active_session().cost_usd, Some(0.25));
        let pu = app
            .active_session()
            .per_profile
            .get("p")
            .expect("attributed to the sending profile");
        assert_eq!(pu.tokens_in, 9_000);
        assert_eq!(pu.tokens_out, 120);
    }

    #[test]
    fn a_summary_applied_twice_is_not_paid_for_twice() {
        // The second delivery is stale — `pending_compaction` was cleared by
        // the first — and must not add to the figures again. Charging from
        // inside `apply_compaction` would have looked equivalent and been
        // wrong here (#387).
        let (mut app, sid, boundary) = app_awaiting_summary();
        let summary = "A real summary of the earlier turns of this session.";

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok(summary.into()),
            usage: Some(summary_usage(9_000, 120, Some(0.25))),
            profile: "p".into(),
            epoch,
        });
        let after_first = app.active_session().tokens_in;
        let blocks = app.active_session().messages.len();

        // Applying the same result again: no usage rides along a second time,
        // and the history is left alone.
        app.apply_compaction(boundary, summary.into());

        assert_eq!(
            app.active_session().tokens_in,
            after_first,
            "no double count"
        );
        assert_eq!(app.active_session().per_profile["p"].tokens_in, 9_000);
        assert_eq!(app.active_session().cost_usd, Some(0.25));
        assert_eq!(
            app.active_session().messages.len(),
            blocks,
            "history untouched"
        );
    }

    #[test]
    fn an_unusable_summary_is_still_paid_for() {
        // The provider billed the request before anyone could tell the reply
        // was too short to use (#378 failure path, #387 accounting).
        let (mut app, sid, boundary) = app_awaiting_summary();

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Err("the model returned a summary too short to be usable".into()),
            usage: Some(summary_usage(9_000, 3, Some(0.2))),
            profile: "p".into(),
            epoch,
        });

        assert_eq!(app.active_session().tokens_in, 9_000);
        assert_eq!(app.active_session().per_profile["p"].tokens_in, 9_000);
        assert_eq!(app.active_session().cost_usd, Some(0.2));
    }

    #[test]
    fn summary_usage_does_not_move_the_compaction_trigger() {
        // `last_prompt_tokens` is the size of the context that was sent, and
        // it is what compaction fires on (#376). The summary's prompt is the
        // head being folded, in a request of its own, so letting it in there
        // would move the trigger for reasons unrelated to how full the
        // session's context is — the same reason arbiter usage is excluded.
        // The accounting is exercised directly: a successful fold clears the
        // figure (#399) and would mask a leak through the event path.
        let (mut app, sid, boundary) = app_awaiting_summary();
        let before = app.active_session().last_prompt_tokens;

        app.record_summary_usage(&summary_usage(9_000, 120, None), "p".into());

        assert_eq!(app.active_session().last_prompt_tokens, before);
        assert_eq!(
            app.active_session().tokens_in,
            9_000,
            "but it is still counted"
        );

        // The fold itself drops the stale figure instead of keeping it.
        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: None,
            profile: "p".into(),
            epoch,
        });

        assert_eq!(
            app.active_session().last_prompt_tokens,
            None,
            "the fold clears it rather than leaving a stale fill"
        );
    }

    #[test]
    fn a_summary_with_no_reported_usage_changes_no_figures() {
        // Providers that report no usage must not turn into zero-token rows.
        let (mut app, sid, boundary) = app_awaiting_summary();

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: None,
            profile: "p".into(),
            epoch,
        });

        assert_eq!(app.active_session().tokens_in, 0);
        assert_eq!(app.active_session().cost_usd, None);
        assert!(app.active_session().per_profile.is_empty());
    }

    #[test]
    fn a_summary_in_flight_is_billed_to_the_profile_that_computed_it() {
        // Cancelling a turn does not abort the summarising call, so it can
        // still be in flight while the user switches profile and sends another
        // turn. Reading `pending_llm_profile` when the result lands would then
        // charge the head of a `p` session to `other` (review of #391).
        let (mut app, sid, boundary) = app_awaiting_summary();
        app.profiles.push(filar_core::LlmProfile {
            name: "other".into(),
            model: "m2".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        });

        // Ctrl+Z, then Ctrl+L to `other`, then a new turn: the session now
        // points at a profile that had nothing to do with the summary.
        app.mode = AppMode::Thinking;
        app.cancel_work();
        app.llm_profile = Some("other".into());
        app.begin_agent_request("another question".into());
        assert_eq!(
            app.active_session().pending_llm_profile.as_deref(),
            Some("other"),
            "the fixture must actually have moved the session's profile on"
        );

        // The summary from the cancelled run finally comes back.
        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: Some(summary_usage(9_000, 120, Some(0.25))),
            profile: "p".into(),
            epoch,
        });

        assert_eq!(app.active_session().per_profile["p"].tokens_in, 9_000);
        let other = app.active_session().per_profile.get("other");
        assert!(
            other.map_or(true, |u| u.tokens_in == 0 && u.tokens_out == 0),
            "the profile that never computed the summary must not be charged for it"
        );
        // The session total is owed either way — the request was billed.
        assert_eq!(app.active_session().tokens_in, 9_000);
    }

    #[test]
    fn summary_usage_lands_in_the_session_that_compacted_not_the_visible_tab() {
        // `record_summary_usage` reaches for `active_session_mut()`, which
        // reads as "whatever tab the user is looking at" — it is not.
        // `handle_agent_event` resolves `session_id` and points `active` at it
        // before any arm runs, restoring the original tab afterwards. Raised
        // twice in review of #391, so it is pinned here rather than argued
        // again.
        let (mut app, sid, boundary) = app_awaiting_summary();
        app.new_tab();
        let other_tab = app.active;
        assert_ne!(
            app.sessions[other_tab].id, sid,
            "the fixture needs two tabs"
        );

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: Some(summary_usage(9_000, 120, Some(0.25))),
            profile: "p".into(),
            epoch,
        });

        let compacted = app
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .expect("session alive");
        assert_eq!(compacted.tokens_in, 9_000);
        assert_eq!(compacted.per_profile["p"].tokens_in, 9_000);
        assert_eq!(
            app.sessions[other_tab].tokens_in, 0,
            "the visible tab pays nothing"
        );
        assert!(app.sessions[other_tab].per_profile.is_empty());
        assert_eq!(app.active, other_tab, "the user's tab must be where it was");
    }

    /// An app whose head has already been folded once.
    fn app_after_one_compaction() -> (App, Vec<ChatBlock>, usize) {
        let (mut app, sid, boundary) = app_awaiting_summary();
        let before = app.active_session().messages.clone();
        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: None,
            profile: "p".into(),
            epoch,
        });
        assert!(
            app.active_session().messages.len() < before.len(),
            "the fixture must actually have compacted something"
        );
        (app, before, boundary)
    }

    #[test]
    fn compaction_moves_the_head_into_the_archive_rather_than_out_of_the_session() {
        // The context shrinks — that is the point — but the record does not.
        // An audit trail with a hole where the head used to be is worth little,
        // and it must not depend on whether compaction happened (#379).
        let (app, before, boundary) = app_after_one_compaction();

        assert_eq!(
            format!("{:?}", app.active_session().folded_history),
            format!("{:?}", &before[..boundary]),
            "every folded block is kept, in order"
        );
        let full = app.full_history();
        assert!(
            full.iter()
                .any(|b| matches!(b, ChatBlock::User(t) if t == "turn 0")),
            "the record still holds the first turn, which the context no longer does"
        );
        // The record reads head, then the summary that stood in for it, then
        // the verbatim tail — so it says both what happened and where the
        // model's view of it was folded.
        // Two blocks more than before: the summary, and the feed line
        // announcing the fold.
        assert_eq!(full.len(), before.len() + 2);
        assert!(
            matches!(full.last(), Some(ChatBlock::System(t)) if t.starts_with("History compacted")),
            "the notice is the last thing on the record"
        );
        for (i, block) in before[..boundary].iter().enumerate() {
            assert_eq!(
                format!("{:?}", &full[i]),
                format!("{:?}", block),
                "head block {i}"
            );
        }
        assert!(
            matches!(full[boundary], ChatBlock::Summary { replaced_blocks, .. } if replaced_blocks == boundary),
            "the summary sits where the fold happened"
        );
        for (i, block) in before[boundary..].iter().enumerate() {
            assert_eq!(
                format!("{:?}", &full[boundary + 1 + i]),
                format!("{:?}", block),
                "tail block {i}"
            );
        }
        // The model-facing context is untouched by any of this.
        assert!(matches!(
            app.messages.first(),
            Some(ChatBlock::Summary { .. })
        ));
    }

    #[test]
    fn the_transcript_is_written_from_the_whole_conversation() {
        let (app, _, _) = app_after_one_compaction();
        let md = messages_to_markdown(&app.full_history(), "test", &None);
        assert!(
            md.contains("turn 0"),
            "the folded head reaches the transcript"
        );
        assert!(md.contains("turn 19"), "so does the tail");
        assert!(
            !messages_to_markdown(&app.messages, "test", &None).contains("turn 0"),
            "and the compacted context alone would not have — which is the bug"
        );
    }

    #[test]
    fn a_reopened_session_keeps_both_the_context_and_the_folded_head() {
        let (mut app, before, boundary) = app_after_one_compaction();
        let saved = crate::runner::session_snapshot(&app, "test", "1", "t");

        app.apply_loaded_session(saved);

        assert_eq!(
            format!("{:?}", app.active_session().folded_history),
            format!("{:?}", &before[..boundary]),
            "the archive came back with the session"
        );
        let full = app.full_history();
        for (i, block) in before[..boundary].iter().enumerate() {
            assert_eq!(
                format!("{:?}", &full[i]),
                format!("{:?}", block),
                "folded block {i} survived the round trip"
            );
        }
    }

    #[test]
    fn loading_a_session_replaces_the_context_as_well_as_the_archive() {
        // Raised in review of #392 as a claim that `apply_loaded_session` sets
        // only `App::messages` and leaves `Session::messages` behind. `App`
        // derefs to the active session, so the two are one field — but the
        // test is cheaper than the argument, and it uses a session whose
        // content differs from the current one so a real divergence would show.
        let (mut app, _, _) = app_after_one_compaction();
        let mut saved = crate::runner::session_snapshot(&app, "test", "1", "t");
        saved.messages = vec![ChatBlock::User("from the saved file".into())];
        saved.folded_history = vec![ChatBlock::User("folded in the saved file".into())];

        app.apply_loaded_session(saved);

        assert!(
            app.active_session()
                .messages
                .iter()
                .any(|b| matches!(b, ChatBlock::User(t) if t == "from the saved file")),
            "the loaded context reached the session, not just App::messages"
        );
        assert!(
            !app.active_session()
                .messages
                .iter()
                .any(|b| matches!(b, ChatBlock::User(t) if t == "turn 19")),
            "and the previous context is gone"
        );
        assert!(
            app.full_history()
                .iter()
                .any(|b| matches!(b, ChatBlock::User(t) if t == "folded in the saved file")),
            "the loaded archive is what the record is built from"
        );
    }

    #[test]
    fn switching_profile_keeps_the_folded_history_and_takes_the_new_threshold() {
        // Ctrl+L changes the profile of the tab, not the history of the
        // session, and the threshold is read from whichever profile is active.
        let (mut app, _, _) = app_after_one_compaction();
        app.profiles.push(filar_core::LlmProfile {
            name: "wide".into(),
            model: "m2".into(),
            api_base_url: "u".into(),
            max_tokens: 4096,
            key_env: "k".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: 900_000,
        });
        let folded = app.active_session().folded_history.clone();
        let messages = app.messages.clone();

        app.mode = AppMode::Normal;
        let ctrl_l = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('l'),
            crossterm::event::KeyModifiers::CONTROL,
        );
        app.handle_key(ctrl_l);

        assert_eq!(
            format!("{:?}", app.active_session().folded_history),
            format!("{:?}", folded),
            "archive intact"
        );
        assert_eq!(
            app.messages
                .iter()
                .filter(|b| !matches!(b, ChatBlock::System(_)))
                .count(),
            messages
                .iter()
                .filter(|b| !matches!(b, ChatBlock::System(_)))
                .count(),
            "the compacted context is intact apart from the switch notice"
        );
        let now = app.llm_profile.clone().expect("a profile is selected");
        assert_eq!(
            app.compact_at_tokens_for(&now),
            if now == "wide" { 900_000 } else { 1_000 },
            "the threshold follows the active profile, with no restart"
        );
    }

    #[test]
    fn cancelling_during_compaction_leaves_the_history_and_the_archive_alone() {
        // Ctrl+Z mid-compaction behaves like a failed summary (#378): nothing
        // is half-folded, and the late result is discarded by the stale guard.
        let (mut app, sid, boundary) = app_awaiting_summary();

        app.mode = AppMode::Thinking;
        app.cancel_work();
        // Snapshot after the cancel notice, so the comparison is about the
        // history and not about that one system line.
        let before = app.active_session().messages.clone();

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: None,
            profile: "p".into(),
            epoch,
        });

        assert_eq!(
            format!("{:?}", app.active_session().messages),
            format!("{:?}", before),
            "history byte for byte"
        );
        assert!(
            app.active_session().folded_history.is_empty(),
            "nothing archived"
        );
        assert_eq!(format!("{:?}", app.full_history()), format!("{:?}", before));
    }

    #[test]
    fn a_reactive_compaction_is_adopted_by_the_session() {
        // The reactive path decides mid-run, so nothing armed
        // `pending_compaction` and the summary that came back was rejected as
        // stale: the retry ran on a compacted history the session never
        // adopted, and the next turn overflowed all over again (review of
        // #390). CompactionStarted is what closes that gap.
        let mut app = app_over_threshold(1_000, 5_000);
        let boundary = filar_core::compaction_boundary(
            &app.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        assert!(boundary > 0, "the fixture must have a compactable head");
        let sid = app.active_session().id;
        let before = app.active_session().messages.len();

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::CompactionStarted {
            session_id: sid,
            boundary,
            epoch,
        });
        assert_eq!(app.active_session().pending_compaction, Some(boundary));

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::HistoryCompacted {
            session_id: sid,
            boundary,
            summary: Ok("A real summary of the earlier turns of this session.".into()),
            usage: None,
            profile: "p".into(),
            epoch,
        });

        assert!(
            app.active_session().messages.len() < before,
            "the session's own history must end up compacted, not just the runner's copy"
        );
        assert!(matches!(
            app.active_session().messages.first(),
            Some(ChatBlock::Summary { .. })
        ));
    }

    #[test]
    fn a_restored_history_of_the_same_length_refuses_the_reactive_boundary() {
        // The length check alone let this through: restore a session with the
        // same number of blocks while the summary is in flight, and the old
        // boundary would be armed against the new history and cut its tail
        // off (review of #390). The epoch is what distinguishes them.
        let mut app = app_over_threshold(1_000, 5_000);
        let sid = app.active_session().id;
        let boundary = filar_core::compaction_boundary(
            &app.active_session().messages,
            filar_core::DEFAULT_KEEP_TURNS,
        );
        let epoch = app.active_session().history_epoch;
        let same_length: Vec<ChatBlock> = (0..app.active_session().messages.len())
            .map(|i| ChatBlock::User(format!("restored {i}")))
            .collect();

        // The user restores a different session of identical length.
        app.active_session_mut().messages = same_length;
        let bumped = app.active_session().history_epoch.wrapping_add(1);
        app.active_session_mut().history_epoch = bumped;

        app.handle_agent_event(TuiEvent::CompactionStarted {
            session_id: sid,
            boundary,
            epoch,
        });

        assert_eq!(
            app.active_session().pending_compaction,
            None,
            "a boundary from the previous history must not arm the new one"
        );
    }

    #[test]
    fn a_manual_compaction_that_helped_turns_the_automatic_one_back_on() {
        // Exhausted, then Ctrl+K folded enough. The commands of that same
        // turn fill the context again: the next turn must compact, not stay
        // silent as an exhausted session does (#819 review).
        let mut app = app_over_threshold(1_000, 5_000);
        let sid = app.active_session().id;
        app.active_session_mut().pending_llm_profile = Some("p".into());
        app.active_session_mut().compacted_without_relief = true;
        app.report_context_fill("p");
        assert!(app.active_session().compaction_exhausted);

        app.request_manual_compaction();
        let boundary = app.active_session().pending_compaction.expect("armed");
        app.apply_compaction(boundary, "A real summary of the earlier turns here.".into());
        for tokens_in in [300, 5_000] {
            app.handle_agent_event(TuiEvent::Agent {
                session_id: sid,
                event: filar_agent::AgentEvent::TokenUsage {
                    tokens_in,
                    tokens_out: 1,
                    cost: None,
                    model: None,
                    arbiter: false,
                },
            });
        }
        app.push_message(ChatBlock::User("next".into()));
        app.report_context_fill("p");
        assert!(app.active_session().pending_compaction.is_some());
    }

    #[test]
    fn a_cancelled_run_s_result_does_not_touch_a_newer_compaction() {
        // Same boundary, older epoch: neither an old summary nor an old
        // failure may take the place of the result being waited for (#819
        // review). Its cost still counts.
        for summary in [
            Ok("A summary made for the cancelled run of this session.".to_string()),
            Err("rate limited".to_string()),
        ] {
            let (mut app, sid, boundary) = app_awaiting_summary();
            let old = app.active_session().history_epoch;
            app.active_session_mut().history_epoch = old + 1;
            let before = app.active_session().messages.len();
            let spent = app.active_session().tokens_in;
            app.handle_agent_event(TuiEvent::HistoryCompacted {
                session_id: sid,
                boundary,
                summary,
                usage: Some(summary_usage(700, 40, None)),
                profile: "p".into(),
                epoch: old,
            });
            assert_eq!(app.active_session().messages.len(), before);
            assert_eq!(app.active_session().pending_compaction, Some(boundary));
            assert_eq!(app.active_session().tokens_in, spent + 700);
        }
    }

    #[test]
    fn a_stale_reactive_boundary_is_still_refused() {
        // Arming must not weaken the guard: a boundary past the end of the
        // history means it moved underneath, and cutting there would lose
        // turns.
        let mut app = app_over_threshold(1_000, 5_000);
        let sid = app.active_session().id;
        let past_end = app.active_session().messages.len() + 5;

        let epoch = app.active_session().history_epoch;
        app.handle_agent_event(TuiEvent::CompactionStarted {
            session_id: sid,
            boundary: past_end,
            epoch,
        });

        assert_eq!(app.active_session().pending_compaction, None);
    }

    #[test]
    fn dropping_back_under_the_threshold_re_arms_compaction() {
        let mut app = app_over_threshold(1_000, 5_000);
        app.report_context_fill("p");
        let boundary = app.active_session().pending_compaction.expect("first arms");
        app.apply_compaction(boundary, "A real summary of the earlier turns here.".into());

        app.active_session_mut().last_prompt_tokens = Some(100);
        app.report_context_fill("p");
        assert!(!app.active_session().compacted_without_relief);
        assert!(!app.active_session().compaction_exhausted);
    }

    #[test]
    fn a_failed_summary_leaves_the_history_byte_for_byte_unchanged() {
        // Losing the head because the summariser misbehaved would be worse
        // than a long context, so the failure path must not touch it (#378).
        let mut app = app_over_threshold(1_000, 5_000);
        app.report_context_fill("p");
        let before = app.active_session().messages.clone();

        app.report_compaction_failure("the model returned a summary too short to be usable".into());

        let after = &app.active_session().messages;
        // Compared through the debug rendering: `ChatBlock` is not `PartialEq`,
        // and "unchanged" here means every field of every block.
        assert_eq!(
            format!("{:?}", &after[..before.len()]),
            format!("{before:?}"),
            "every existing block must survive a failed summary untouched"
        );
        assert_eq!(app.active_session().pending_compaction, None);
        assert!(
            matches!(after.last(), Some(ChatBlock::System(s)) if s.contains("compaction failed")),
            "the failure must be visible, got {:?}",
            after.last()
        );
    }

    #[test]
    fn threshold_follows_the_active_profile() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![
            filar_core::LlmProfile {
                name: "big".into(),
                model: "g".into(),
                api_base_url: "u".into(),
                max_tokens: 4096,
                key_env: "k".into(),
                temperature: None,
                top_p: None,
                extra_body: None,
                compact_at_tokens: 900_000,
            },
            filar_core::LlmProfile {
                name: "small".into(),
                model: "d".into(),
                api_base_url: "u".into(),
                max_tokens: 4096,
                key_env: "k".into(),
                temperature: None,
                top_p: None,
                extra_body: None,
                compact_at_tokens: 100_000,
            },
        ];
        assert_eq!(app.compact_at_tokens_for("big"), 900_000);
        assert_eq!(app.compact_at_tokens_for("small"), 100_000);
        assert_eq!(
            app.compact_at_tokens_for("missing"),
            filar_core::DEFAULT_COMPACT_AT_TOKENS,
            "an unknown profile falls back to the built-in default"
        );
    }

    #[test]
    fn begin_agent_request_sets_pending_llm_profile() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "glm".into(),
            api_base_url: "".into(),
            max_tokens: 1024,
            key_env: "K".into(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        }];
        app.llm_profile = Some("glm".into());
        app.begin_agent_request("hello".into());
        assert_eq!(
            app.active_session().pending_llm_profile.as_deref(),
            Some("glm")
        );
        assert!(app.agent_running);
        assert_eq!(app.mode, AppMode::Thinking);
    }

    #[test]
    fn token_usage_attributed_to_send_time_profile_not_current() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.profiles = vec![
            filar_core::LlmProfile {
                name: "glm".into(),
                model: "glm".into(),
                api_base_url: "".into(),
                max_tokens: 1024,
                key_env: "K".into(),
                temperature: None,
                top_p: None,
                extra_body: None,
                compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
            },
            filar_core::LlmProfile {
                name: "ds".into(),
                model: "ds".into(),
                api_base_url: "".into(),
                max_tokens: 1024,
                key_env: "K".into(),
                temperature: None,
                top_p: None,
                extra_body: None,
                compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
            },
        ];
        // Send time: profile = glm, so pending = glm.
        app.llm_profile = Some("glm".into());
        app.begin_agent_request("hello".into());
        // Ctrl+L to ds BEFORE response arrives — active profile changes.
        app.llm_profile = Some("ds".into());
        // TokenUsage must attribute to glm (pending), not ds (current).
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 10,
                tokens_out: 20,
                cost: None,
                model: Some("served-glm".into()),
                arbiter: false,
            },
        });
        assert_eq!(app.sessions[0].per_profile["glm"].tokens_in, 10);
        assert_eq!(app.sessions[0].per_profile["glm"].tokens_out, 20);
        assert_eq!(app.sessions[0].model_per_profile["glm"], "served-glm");
        // ds profile must NOT have received the usage.
        let ds_usage = app.sessions[0].per_profile.get("ds");
        assert!(
            ds_usage.map_or(true, |u| u.tokens_in == 0 && u.tokens_out == 0),
            "ds profile must not have usage attributed to it"
        );
    }

    #[test]
    fn token_usage_without_pending_falls_back_to_default_not_panic() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.default_profile_name = "fallback-profile".into();
        app.handle_agent_event(TuiEvent::Agent {
            session_id: app.sessions[0].id,
            event: filar_agent::AgentEvent::TokenUsage {
                tokens_in: 10,
                tokens_out: 20,
                cost: None,
                model: None,
                arbiter: false,
            },
        });
        let pu = app.sessions[0].per_profile.get("fallback-profile").unwrap();
        assert_eq!(pu.tokens_in, 10);
        assert_eq!(pu.tokens_out, 20);
    }

    // ── Ctrl+O host selection overlay tests (#206) ────────────────────

    fn make_ssh_target(name: &str) -> filar_core::SshTarget {
        filar_core::SshTarget {
            name: name.into(),
            host: "host".into(),
            port: 22,
            user: "user".into(),
            auth: filar_core::SshAuth::Agent,
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        }
    }

    fn make_ssh_target_tagged(name: &str, tags: &[&str]) -> filar_core::SshTarget {
        let mut t = make_ssh_target(name);
        t.tags = tags.iter().map(|s| (*s).to_string()).collect();
        t
    }

    /// Type `s` into the open host-selection overlay (#415).
    fn host_select_type(app: &mut App, s: &str) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        for c in s.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    /// Press one unmodified key in the host-selection overlay (#415).
    fn host_select_press(app: &mut App, code: crossterm::event::KeyCode) {
        app.handle_key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    #[test]
    fn ctrl_o_opens_host_select_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a"), make_ssh_target("srv-b")];
        app.open_host_select();
        assert!(app.host_select_visible);
        // Cursor starts at 0 (local) since no SSH connection active.
        assert_eq!(app.host_select_index, 0);
    }

    #[test]
    fn host_select_navigate_down_then_up() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a"), make_ssh_target("srv-b")];
        app.open_host_select();
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        // Down → srv-a.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.host_select_index, 1);
        // Down → srv-b.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.host_select_index, 2);
        // Down → stays at last (no wrap).
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.host_select_index, 2);
        // Up → srv-a.
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.host_select_index, 1);
        // Up → local.
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.host_select_index, 0);
        // Up → stays at 0 (no wrap).
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.host_select_index, 0);
    }

    #[test]
    fn host_select_enter_triggers_connect() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a")];
        app.open_host_select();
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        // Navigate to srv-a.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        // Enter → select.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.host_select_visible, "overlay must close on Enter");
        assert_eq!(app.target_name, "~srv-a");
        assert!(app.ctrl_o_needs_connect, "connect must be triggered");
        assert_eq!(app.ctrl_o_selection, Some(1));
    }

    #[test]
    fn host_select_tears_down_interactive_terminal() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a")];
        let sid = app.sessions[0].id;
        app.cwd = Some("/old/host/path".into());
        app.enter_interactive(crate::terminal::TerminalModel::new(80, 24));
        app.hide_interactive_view(); // PTY kept; model still present
        assert!(app.terminal.is_some());
        let _ = app.take_pending_cwd_sync(); // discard hide sync for this assert

        app.open_host_select();
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(
            app.terminal.is_none(),
            "old TerminalModel must be cleared (#339)"
        );
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.cwd.is_none(), "stale host cwd must clear during switch");
        assert_eq!(
            app.take_pending_term_teardown(),
            vec![sid],
            "runner must close the old PTY backend"
        );
        app.show_interactive_view();
        assert_eq!(
            app.mode,
            AppMode::Normal,
            "cannot reuse old interactive view without a model"
        );
        assert!(app.ctrl_o_needs_connect);
    }

    #[test]
    fn host_select_esc_cancels() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a")];
        let before = app.target_name.clone();
        app.open_host_select();
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.host_select_visible, "overlay must close on Esc");
        assert_eq!(
            app.target_name, before,
            "target_name must be unchanged on cancel"
        );
        assert!(!app.ctrl_o_needs_connect, "no connect on cancel");
    }

    #[test]
    fn host_select_enter_local_selects_local() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a")];
        app.open_host_select();
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        // Stay at index 0 (local) and press Enter.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.target_name, "~local");
        assert!(app.ctrl_o_needs_connect);
        assert_eq!(app.ctrl_o_selection, Some(0));
    }

    #[test]
    fn host_select_cancels_previous_token_on_select() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv-a")];
        let token = tokio_util::sync::CancellationToken::new();
        app.ctrl_o_cancel = Some(token.clone());
        app.open_host_select();
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            token.is_cancelled(),
            "previous token must be cancelled on select"
        );
    }

    #[test]
    fn host_select_empty_targets_shows_local() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![];
        app.open_host_select();
        assert!(app.host_select_visible);
        assert_eq!(app.host_select_index, 0);
        // Select local.
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.target_name, "~local");
    }

    #[test]
    fn host_select_search_filters_and_selects_target() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            make_ssh_target("srv-alpha"),
            make_ssh_target("web-beta"),
            make_ssh_target("db-gamma"),
        ];
        app.open_host_select();
        host_select_type(&mut app, "WEB"); // case-insensitive substring
        assert_eq!(
            app.host_select_rows(),
            vec![
                HostSelectRow::Header {
                    tag: None,
                    count: 1
                },
                HostSelectRow::Target(1),
            ],
            "only web-beta must survive the filter"
        );
        assert_eq!(
            app.host_select_index, 2,
            "cursor snaps to the only visible target"
        );
        host_select_press(&mut app, KeyCode::Enter);
        assert!(!app.host_select_visible);
        assert_eq!(app.target_name, "~web-beta");
        assert_eq!(
            app.ctrl_o_selection,
            Some(2),
            "flat index contract (0 = local)"
        );
    }

    #[test]
    fn host_select_search_matches_host_port_and_tags() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let mut box1 = make_ssh_target_tagged("box-1", &["prod"]);
        box1.host = "10.9.9.9".into();
        box1.port = 2222;
        app.ssh_targets = vec![box1, make_ssh_target("web-2")];
        app.open_host_select();
        host_select_type(&mut app, "10.9");
        assert_eq!(
            app.host_select_rows(),
            vec![
                HostSelectRow::Header {
                    tag: Some("prod".into()),
                    count: 1
                },
                HostSelectRow::Target(0),
            ],
            "query must match the host field"
        );
        host_select_press(&mut app, KeyCode::Esc); // clears the query
        assert!(app.host_select_query.is_empty());
        assert!(
            app.host_select_visible,
            "Esc only clears when a filter is set"
        );
        host_select_type(&mut app, "prod");
        assert_eq!(
            app.host_select_rows(),
            vec![
                HostSelectRow::Header {
                    tag: Some("prod".into()),
                    count: 1
                },
                HostSelectRow::Target(0),
            ],
            "query must match tags"
        );
    }

    #[test]
    fn host_select_tab_cycles_tag_filter() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            make_ssh_target_tagged("a", &["prod"]),
            make_ssh_target_tagged("b", &["web"]),
            make_ssh_target("c"),
        ];
        app.open_host_select();
        host_select_press(&mut app, KeyCode::Tab);
        assert_eq!(app.host_select_tag_filter.as_deref(), Some("prod"));
        assert_eq!(
            app.host_select_rows(),
            vec![
                HostSelectRow::Header {
                    tag: Some("prod".into()),
                    count: 1
                },
                HostSelectRow::Target(0),
            ],
            "local hides, only the tagged host remains"
        );
        assert_eq!(
            app.host_select_index, 1,
            "cursor snaps out of the hidden local row"
        );
        host_select_press(&mut app, KeyCode::Tab);
        assert_eq!(app.host_select_tag_filter.as_deref(), Some("web"));
        host_select_press(&mut app, KeyCode::Tab);
        assert_eq!(
            app.host_select_tag_filter, None,
            "cycle wraps back to no filter"
        );
        assert_eq!(app.host_select_rows().len(), 7, "full grouped view returns");
        host_select_press(&mut app, KeyCode::BackTab);
        assert_eq!(
            app.host_select_tag_filter.as_deref(),
            Some("web"),
            "BackTab cycles backwards"
        );
    }

    #[test]
    fn host_select_navigation_skips_group_headers() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            make_ssh_target_tagged("a", &["prod"]),
            make_ssh_target_tagged("b", &["web"]),
            make_ssh_target("c"),
        ];
        app.open_host_select(); // local
        host_select_press(&mut app, KeyCode::Down);
        assert_eq!(app.host_select_index, 1, "down skips the prod header");
        host_select_press(&mut app, KeyCode::Down);
        assert_eq!(app.host_select_index, 2, "down skips the web header");
        host_select_press(&mut app, KeyCode::Down);
        assert_eq!(app.host_select_index, 3, "down skips the untagged header");
        host_select_press(&mut app, KeyCode::Down);
        assert_eq!(app.host_select_index, 3, "no wrap at the end");
        host_select_press(&mut app, KeyCode::Up);
        host_select_press(&mut app, KeyCode::Up);
        host_select_press(&mut app, KeyCode::Up);
        assert_eq!(app.host_select_index, 0);
        host_select_press(&mut app, KeyCode::Up);
        assert_eq!(app.host_select_index, 0, "no wrap at the top");
    }

    #[test]
    fn host_select_no_matches_blocks_enter_until_cleared() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv")];
        app.open_host_select();
        host_select_type(&mut app, "zzz");
        assert!(app.host_select_rows().is_empty());
        host_select_press(&mut app, KeyCode::Enter);
        assert!(
            app.host_select_visible,
            "Enter with no visible match must be a no-op"
        );
        assert!(!app.ctrl_o_needs_connect);
        host_select_press(&mut app, KeyCode::Esc); // clears the query, keeps the overlay
        assert!(app.host_select_visible);
        assert!(app.host_select_query.is_empty());
        assert_eq!(
            app.host_select_rows().len(),
            3,
            "local + header + srv return"
        );
        host_select_press(&mut app, KeyCode::Esc); // closes
        assert!(!app.host_select_visible);
    }

    #[test]
    fn host_select_backspace_edits_query_and_restores_view() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("srv"), make_ssh_target("db")];
        app.open_host_select();
        host_select_type(&mut app, "sr");
        assert_eq!(app.host_select_rows().len(), 2, "header + srv only");
        host_select_press(&mut app, KeyCode::Backspace);
        assert_eq!(app.host_select_query, "s");
        host_select_press(&mut app, KeyCode::Backspace);
        assert!(app.host_select_query.is_empty());
        assert_eq!(
            app.host_select_rows().len(),
            4,
            "local + header + both hosts return"
        );
    }

    #[test]
    fn host_select_groups_by_primary_tag_with_untagged_last() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            make_ssh_target_tagged("a", &["prod", "db"]),
            make_ssh_target_tagged("b", &["prod"]),
            make_ssh_target("c"),
            make_ssh_target_tagged("d", &["web", "prod"]),
        ];
        app.open_host_select();
        assert_eq!(
            app.host_select_rows(),
            vec![
                HostSelectRow::Local,
                HostSelectRow::Header {
                    tag: Some("prod".into()),
                    count: 2
                },
                HostSelectRow::Target(0),
                HostSelectRow::Target(1),
                HostSelectRow::Header {
                    tag: Some("web".into()),
                    count: 1
                },
                HostSelectRow::Target(3),
                HostSelectRow::Header {
                    tag: None,
                    count: 1
                },
                HostSelectRow::Target(2),
            ],
            "primary-tag groups in first-appearance order, untagged last"
        );
    }

    #[test]
    fn host_select_reopen_resets_filters() {
        use crossterm::event::KeyCode;
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target_tagged("a", &["prod"])];
        app.open_host_select();
        host_select_type(&mut app, "a");
        host_select_press(&mut app, KeyCode::Tab);
        assert!(!app.host_select_query.is_empty());
        assert!(app.host_select_tag_filter.is_some());
        host_select_press(&mut app, KeyCode::Esc); // clears filters
        host_select_press(&mut app, KeyCode::Esc); // closes
        assert!(!app.host_select_visible);
        app.open_host_select();
        assert!(
            app.host_select_query.is_empty(),
            "reopen starts from a fresh query"
        );
        assert_eq!(
            app.host_select_tag_filter, None,
            "reopen starts with no tag filter"
        );
    }

    #[test]
    fn parse_ssh_info_parses_user_host_port() {
        let (user, host, port) = parse_ssh_info("root@10.0.0.5:22").unwrap();
        assert_eq!(user, "root");
        assert_eq!(host, "10.0.0.5");
        assert_eq!(port, 22);
    }

    #[test]
    fn parse_ssh_info_defaults_port() {
        let (user, host, port) = parse_ssh_info("admin@devbox").unwrap();
        assert_eq!(user, "admin");
        assert_eq!(host, "devbox");
        assert_eq!(port, 22);
    }

    #[test]
    fn parse_ssh_info_rejects_malformed() {
        assert!(parse_ssh_info("no-at-sign").is_none());
        assert!(parse_ssh_info("").is_none());
    }

    #[test]
    fn parse_ssh_info_handles_ipv6_brackets() {
        let (user, host, port) = parse_ssh_info("root@[::1]:22").unwrap();
        assert_eq!(user, "root");
        assert_eq!(host, "::1");
        assert_eq!(port, 22);
    }

    #[test]
    fn parse_ssh_info_handles_ipv6_without_port() {
        let (user, host, port) = parse_ssh_info("root@[::1]").unwrap();
        assert_eq!(user, "root");
        assert_eq!(host, "::1");
        assert_eq!(port, 22);
    }

    #[test]
    fn parse_ssh_info_rejects_garbage_after_bracket() {
        assert!(parse_ssh_info("root@[::1]oops").is_none());
        assert!(parse_ssh_info("root@[::1]:22oops").is_none());
    }

    #[test]
    fn status_target_ssh_shows_alias_host_pwd() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        app.cwd = Some("/home/deploy".into());
        assert_eq!(app.status_target(), "prod 10.0.0.5 /home/deploy");
    }

    #[test]
    fn status_target_ssh_without_alias_shows_host_pwd() {
        let mut app = App::new("root@10.0.0.5:22".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        app.cwd = Some("/root".into());
        assert_eq!(app.status_target(), "10.0.0.5 /root");
    }

    #[test]
    fn status_target_local_shows_name_and_pwd() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.cwd = Some("/tmp/proj".into());
        assert_eq!(app.status_target(), "local /tmp/proj");
    }

    #[test]
    fn status_target_omits_pwd_when_unknown() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        app.cwd = None;
        assert_eq!(app.status_target(), "prod 10.0.0.5");
    }

    #[test]
    fn active_ssh_tags_matches_by_user_host_port() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        let mut t = make_ssh_target("prod");
        t.user = "root".into();
        t.host = "10.0.0.5".into();
        t.tags = vec!["prod".into(), "web".into()];
        app.ssh_targets = vec![t];
        assert_eq!(app.active_ssh_tags(), vec!["prod", "web"]);
    }

    #[test]
    fn active_ssh_tags_empty_for_unmatched_host_and_local() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        // Same host but a different port must not match.
        app.ssh_info = Some("root@10.0.0.5:2222".into());
        let mut t = make_ssh_target("prod");
        t.user = "root".into();
        t.host = "10.0.0.5".into();
        t.tags = vec!["prod".into()];
        app.ssh_targets = vec![t];
        assert!(app.active_ssh_tags().is_empty());

        app.ssh_info = None;
        assert!(
            app.active_ssh_tags().is_empty(),
            "local session has no tags"
        );
    }

    // ── Tag policies tighten confirm_mode (#414) ────────────────

    /// App with global allowlist, a `prod → always` policy, and a
    /// prod-tagged plus a test-tagged target.
    fn app_with_prod_policy() -> App {
        let mut app = App::new("local".into(), CommandConfirmMode::Allowlist);
        app.global_confirm_mode = CommandConfirmMode::Allowlist;
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: CommandConfirmMode::Always,
        }];
        let mut prod = make_ssh_target("prod-box");
        prod.host = "10.0.0.7".into();
        prod.tags = vec!["prod".into()];
        let mut test = make_ssh_target("test-box");
        test.host = "10.0.0.9".into();
        test.tags = vec!["test".into()];
        app.ssh_targets = vec![prod, test];
        app
    }

    #[test]
    fn tag_policy_tightens_and_releases_on_target_switch() {
        // The DoD scenario (#414): switching between a test- and a prod-tagged
        // host changes the effective mode — and back.
        let mut app = app_with_prod_policy();
        app.ssh_info = Some("user@10.0.0.9:22".into()); // test host
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);

        app.ssh_info = Some("user@10.0.0.7:22".into()); // prod host
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        app.ssh_info = Some("user@10.0.0.9:22".into()); // back to test
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn tag_policy_looser_than_global_cannot_open_the_host() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.global_confirm_mode = CommandConfirmMode::Always;
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: CommandConfirmMode::Never,
        }];
        let mut prod = make_ssh_target("prod-box");
        prod.host = "10.0.0.7".into();
        prod.tags = vec!["prod".into()];
        app.ssh_targets = vec![prod];
        app.ssh_info = Some("user@10.0.0.7:22".into());
        app.sync_confirm_mode();
        assert_eq!(
            app.confirm_mode,
            CommandConfirmMode::Always,
            "a tag policy must never loosen the global mode"
        );
    }

    #[test]
    fn tab_own_mode_is_lifted_to_the_policy_floor() {
        // A tab whose own mode is looser than the floor (e.g. restored from
        // an older session) is lifted on sync — the floor is not optional.
        let mut app = app_with_prod_policy();
        app.active_session_mut().confirm_mode = CommandConfirmMode::Never;
        app.ssh_info = Some("user@10.0.0.7:22".into());
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);
    }

    #[test]
    fn select_host_tightens_immediately_and_holds_until_settled() {
        // Choosing a policy-tagged host in Ctrl+O raises the mode at once,
        // without waiting for the (possibly failing) connect (#414).
        let mut app = app_with_prod_policy();
        app.ssh_info = Some("user@10.0.0.7:22".into()); // on prod-box
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        // Selecting a target without restrictive tags must not release the
        // floor before the transport switches: until `TransportChanged` the
        // commands still run on prod-box (#414 review).
        app.open_host_select();
        app.host_select_index = 0; // local
        app.select_host();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        // The swap lands on local (the runner updates the per-session info
        // before settling) → the floor releases.
        app.ssh_info = None;
        app.settle_pending_swap();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);

        // And the other direction: a policy host tightens at once and keeps
        // its floor once the connect lands.
        app.open_host_select();
        app.host_select_index = 1; // prod-box
        app.select_host();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);
        app.ssh_info = Some("user@10.0.0.7:22".into());
        app.settle_pending_swap();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);
    }

    #[test]
    fn pending_swap_floor_survives_mid_window_syncs() {
        // F2 or a tab switch while the connect is in flight must not reset
        // the pre-swap tightening: sync folds the pending target next to
        // the active transport (#414 review).
        let mut app = app_with_prod_policy();
        app.open_host_select();
        app.host_select_index = 1; // prod-box
        app.select_host();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        app.sync_confirm_mode(); // e.g. a tab switch while connecting
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        app.toggle_explain_mode(); // F2 on …
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);
        app.toggle_explain_mode(); // … and off again
        assert_eq!(
            app.confirm_mode,
            CommandConfirmMode::Always,
            "the pending floor must survive the toggle"
        );

        // The connect dies without a swap: the pending floor drops and the
        // active (unchanged) transport's fold governs again.
        app.settle_pending_swap();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn aborted_swap_keeps_the_active_transport_floor() {
        // A failed connect leaves the tab on the old transport: after the
        // attempt settles, that transport's floor — not the abandoned
        // target's — governs (#414 review).
        let mut app = app_with_prod_policy();
        app.ssh_info = Some("user@10.0.0.7:22".into()); // on prod-box
        app.sync_confirm_mode();
        app.open_host_select();
        app.host_select_index = 0; // local pending
        app.select_host();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        app.settle_pending_swap(); // connect failed — no swap happened
        assert_eq!(
            app.confirm_mode,
            CommandConfirmMode::Always,
            "still on prod-box"
        );

        // Leaving the policy host later releases the floor.
        app.ssh_info = None;
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn cancelling_password_entry_settles_the_pending_swap() {
        // Esc at the password prompt cancels the pending Ctrl+O connect:
        // its floor stops being folded and only the active transport's
        // tags hold (#414 review).
        let mut app = app_with_prod_policy();
        app.open_host_select();
        app.host_select_index = 1; // prod-box
        app.select_host();
        app.ctrl_o_pending_target = Some(make_ssh_target("prod-box"));
        app.mode = AppMode::PasswordInput;
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(
            app.ctrl_o_pending_tags.is_none(),
            "the pending floor must settle"
        );
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn status_target_with_tags_places_segment_between_host_and_pwd() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        app.cwd = Some("/home/deploy".into());
        assert_eq!(
            app.status_target_with_tags(Some("[prod]")),
            "prod 10.0.0.5 [prod] /home/deploy"
        );
    }

    #[test]
    fn format_tags_segment_is_all_or_nothing() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        let mut t = make_ssh_target("prod");
        t.user = "root".into();
        t.host = "10.0.0.5".into();
        t.tags = vec!["work".into(), "prod".into()];
        app.ssh_targets = vec![t];
        assert_eq!(app.format_tags_segment(80).as_deref(), Some("[work,prod]"));
        // One cell short: the whole segment drops, never a partial list.
        assert_eq!(app.format_tags_segment("[work,prod]".len() - 1), None);
    }

    #[test]
    fn format_tags_segment_none_without_tags() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        let mut t = make_ssh_target("prod");
        t.user = "root".into();
        t.host = "10.0.0.5".into();
        app.ssh_targets = vec![t];
        assert_eq!(app.format_tags_segment(80), None);
    }

    #[test]
    fn format_tags_segment_strips_control_characters() {
        // Config-sourced tags never pass through the launcher's parse_tags;
        // the render sink must strip escape sequences on its own
        // (#413 review).
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        let mut t = make_ssh_target("prod");
        t.user = "root".into();
        t.host = "10.0.0.5".into();
        t.tags = vec!["prod\u{1b}]0;x".into(), "\u{7}".into(), "web".into()];
        app.ssh_targets = vec![t];
        assert_eq!(
            app.format_tags_segment(80).as_deref(),
            Some("[prod]0;x,web]")
        );

        // Nothing printable left → no segment at all.
        app.ssh_targets[0].tags = vec!["\u{1b}\u{7}".into()];
        assert_eq!(app.format_tags_segment(80), None);
    }

    #[test]
    fn format_tags_segment_measures_cells_not_chars() {
        let mut app = App::new("prod".into(), CommandConfirmMode::Always);
        app.ssh_info = Some("root@10.0.0.5:22".into());
        let mut t = make_ssh_target("prod");
        t.user = "root".into();
        t.host = "10.0.0.5".into();
        t.tags = vec!["中".into()];
        app.ssh_targets = vec![t];
        // "[中]" is 3 chars but 4 terminal cells — the budget is in cells.
        assert_eq!(app.format_tags_segment(3), None);
        assert_eq!(app.format_tags_segment(4).as_deref(), Some("[中]"));
    }

    #[test]
    fn cwd_changed_event_sets_session_cwd() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.handle_agent_event(TuiEvent::CwdChanged {
            session_id: sid,
            cwd: "/var/log".into(),
        });
        assert_eq!(app.cwd.as_deref(), Some("/var/log"));
    }

    #[test]
    fn cwd_changed_routes_to_named_session_not_active() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.new_tab();
        let inactive_id = app.sessions[0].id;
        let active_id = app.sessions[1].id;
        assert_eq!(app.sessions[app.active].id, active_id);
        let active_cwd = app.sessions[1].cwd.clone();
        app.handle_agent_event(TuiEvent::CwdChanged {
            session_id: inactive_id,
            cwd: "/opt/bg".into(),
        });
        assert_eq!(app.sessions[0].cwd.as_deref(), Some("/opt/bg"));
        assert_eq!(app.sessions[1].cwd, active_cwd);
        assert_eq!(app.active, 1, "active tab must not change");
    }

    #[test]
    fn truncate_pwd_keeps_tail() {
        assert_eq!(truncate_pwd("/a", 24), "/a");
        let long = "/very/long/path/that/exceeds/limit";
        let t = truncate_pwd(long, 24);
        assert!(t.starts_with('…'), "{t}");
        assert!(
            t.ends_with("exceeds/limit") || t.ends_with(long.rsplit('/').next().unwrap()),
            "{t}"
        );
        assert!(t.chars().count() <= 24, "{t}");
    }

    #[test]
    fn f3_toggles_session_select_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
        assert!(app.session_select_visible, "F3 must open the overlay");
        app.handle_key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
        assert!(!app.session_select_visible, "F3 must close the overlay");
    }

    #[test]
    fn session_select_esc_cancels() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.session_select_metas = vec![filar_core::SessionMeta {
            id: "1".into(),
            timestamp: "t".into(),
            target: "t".into(),
            llm_profile: None,
            ssh_info: None,
            model: None,
            api_base_url: None,
            preview: String::new(),
            fleet_group: None,
            winrm: None,
            net: None,
            db: None,
        }];
        app.session_select_visible = true;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.session_select_visible);
    }

    #[test]
    fn apply_loaded_session_restores_messages_and_profile() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.default_profile_name = "glm".into();
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "glm-5.1".into(),
            api_base_url: String::new(),
            max_tokens: 1024,
            key_env: String::new(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        }];
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "prod".into(),
            llm_profile: Some("glm".into()),
            messages: vec![ChatBlock::User("hello".into())],
            input_history: vec!["ls".into()],
            tokens_in: 11,
            tokens_out: 22,
            cost_usd: Some(0.5),
            per_profile: HashMap::new(),
            last_served_model: Some("glm-5.1".into()),
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        assert!(app
            .messages
            .iter()
            .any(|b| matches!(b, ChatBlock::User(s) if s == "hello")));
        assert!(app.input_history().iter().any(|s| s == "ls"));
        assert_eq!(app.tokens_in, 11);
        assert_eq!(app.tokens_out, 22);
        assert_eq!(app.llm_profile.as_deref(), Some("glm"));
        assert_eq!(app.target_name, "prod");
        assert!(app.ssh_info.is_none());
        assert!(app.pending_ssh.is_none());
    }

    #[test]
    fn apply_loaded_session_clears_measured_context_state() {
        // The compaction figures describe the request this tab last sent, not
        // the history being loaded over it. Carrying them across a restore
        // would report a crossing that never happened for the new history, or
        // keep a real one suppressed.
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "glm-5.1".into(),
            api_base_url: String::new(),
            max_tokens: 1024,
            key_env: String::new(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: 50_000,
        }];
        app.default_profile_name = "glm".into();
        app.llm_profile = Some("glm".into());
        app.active_session_mut().last_prompt_tokens = Some(250_000);
        app.active_session_mut().context_full_notice_shown = true;
        app.active_session_mut().compacted_without_relief = true;
        app.active_session_mut().compaction_exhausted = true;

        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "prod".into(),
            llm_profile: Some("glm".into()),
            messages: vec![ChatBlock::User("fresh start".into())],
            input_history: vec![],
            tokens_in: 11,
            tokens_out: 22,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);

        assert!(
            !app.active_session().compacted_without_relief,
            "a restored history must not inherit the previous one's verdict"
        );
        assert!(!app.active_session().compaction_exhausted);
        assert_eq!(app.active_session().last_prompt_tokens, None);
        assert!(!app.active_session().context_full_notice_shown);

        // And the stale figure must not produce a notice on the next request.
        let before = app.active_session().messages.len();
        app.begin_agent_request("hello".into());
        assert_eq!(
            app.active_session().messages.len(),
            before,
            "a restored session has no measurement yet, so nothing is reported"
        );
    }

    #[test]
    fn apply_loaded_session_ssh_reconnects() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "prod".into(),
            llm_profile: None,
            messages: vec![],
            input_history: vec![],
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: Some("root@10.0.0.5:22".into()),
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        assert_eq!(
            app.pending_ssh,
            Some(("root".into(), "10.0.0.5".into(), 22))
        );
        // The tab must not claim to be remote until the connection is actually
        // established: `ssh_info`/`target_name` stay untouched and the password
        // prompt opens immediately (#287).
        assert_eq!(app.ssh_info.as_deref(), None);
        assert_eq!(app.target_name, "local");
        assert_eq!(app.mode, AppMode::PasswordInput);
    }

    #[test]
    fn apply_loaded_session_clears_stale_pending_ssh() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.pending_ssh = Some(("old".into(), "old-host".into(), 22));
        app.pending_ssh_password = Some("secret".into());
        let token = tokio_util::sync::CancellationToken::new();
        app.pending_ssh_cancel = Some(token.clone());
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "local".into(),
            llm_profile: None,
            messages: vec![],
            input_history: vec![],
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        assert!(
            app.pending_ssh.is_none(),
            "stale pending_ssh must be cleared"
        );
        assert!(app.pending_ssh_password.is_none());
        assert!(
            token.is_cancelled(),
            "in-flight pending_ssh must be cancelled"
        );
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[tokio::test]
    async fn apply_loaded_session_aborts_pending_ssh_task() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            std::future::pending::<()>().await;
            let _ = tx.send(());
        });
        app.pending_ssh_handle = Some(handle);
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "local".into(),
            llm_profile: None,
            messages: vec![],
            input_history: vec![],
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        assert!(
            app.pending_ssh_handle.is_none(),
            "handle must be taken on reset"
        );
        // The spawned task is aborted, so its oneshot sender is dropped without
        // sending — awaiting the receiver resolves to `Err`.
        assert!(rx.await.is_err(), "aborted task must not run to completion");
    }

    #[tokio::test]
    async fn apply_loaded_session_aborts_ctrl_o_task() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            std::future::pending::<()>().await;
            let _ = tx.send(());
        });
        app.ctrl_o_handle = Some(handle);
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "local".into(),
            llm_profile: None,
            messages: vec![],
            input_history: vec![],
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        assert!(
            app.ctrl_o_handle.is_none(),
            "ctrl_o handle must be taken on reset"
        );
        assert!(
            rx.await.is_err(),
            "aborted Ctrl+O task must not run to completion"
        );
    }

    #[test]
    fn apply_loaded_session_ssh_matches_target_autoconnects() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![filar_core::SshTarget {
            name: "srv-a".into(),
            host: "10.0.0.5".into(),
            port: 22,
            user: "root".into(),
            auth: filar_core::SshAuth::Password { password: None },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        }];
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "prod".into(),
            llm_profile: None,
            messages: vec![],
            input_history: vec![],
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: Some("root@10.0.0.5:22".into()),
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        // Matching target → routed through the Ctrl+O connect path (password
        // auto-resolved in the runner), not the manual password prompt.
        assert!(
            app.ctrl_o_needs_connect,
            "matched target must trigger connect"
        );
        assert_eq!(app.ctrl_o_selection, Some(1));
        assert_eq!(app.target_name, "~srv-a");
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.pending_ssh.is_none());
    }

    #[test]
    fn apply_loaded_session_resets_profile_when_none() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.default_profile_name = "glm".into();
        app.profiles = vec![filar_core::LlmProfile {
            name: "glm".into(),
            model: "glm-5.1".into(),
            api_base_url: String::new(),
            max_tokens: 1024,
            key_env: String::new(),
            temperature: None,
            top_p: None,
            extra_body: None,
            compact_at_tokens: filar_core::DEFAULT_COMPACT_AT_TOKENS,
        }];
        app.llm_profile = Some("other".into());
        let session = filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "local".into(),
            llm_profile: None,
            messages: vec![],
            input_history: vec![],
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        };
        app.apply_loaded_session(session);
        assert_eq!(app.llm_profile.as_deref(), Some("glm"));
    }

    #[test]
    fn password_needed_sets_pending_and_switches_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let target = filar_core::SshTarget {
            name: "srv".into(),
            host: "h".into(),
            port: 22,
            user: "u".into(),
            auth: filar_core::SshAuth::Password { password: None },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        app.handle_agent_event(TuiEvent::PasswordNeeded {
            session_id: app.sessions[0].id,
            target: target.clone(),
        });
        assert!(
            app.ctrl_o_pending_target.is_some(),
            "pending ctrl+o target must be set"
        );
        assert!(
            app.ctrl_o_pending_session_id.is_some(),
            "pending session id must be set"
        );
        assert_eq!(app.mode, AppMode::PasswordInput);
    }

    #[test]
    fn an_encrypted_key_asks_for_its_passphrase_by_name() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        let target = filar_core::SshTarget {
            name: "srv".into(),
            host: "h".into(),
            port: 22,
            user: "u".into(),
            auth: filar_core::SshAuth::Key {
                path: Some(std::path::PathBuf::from("/keys/id_srv")),
                passphrase: None,
            },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        };
        app.handle_agent_event(TuiEvent::PasswordNeeded {
            session_id: app.sessions[0].id,
            target,
        });
        assert_eq!(app.mode, AppMode::PasswordInput);
        let asked = app.messages.iter().rev().find_map(|m| match m {
            ChatBlock::System(t) => Some(t.clone()),
            _ => None,
        });
        let asked = asked.expect("a prompt line");
        assert!(asked.contains("passphrase for SSH key"), "{asked}");
        assert!(
            asked.contains("id_srv") && asked.contains("(srv)"),
            "{asked}"
        );
    }

    #[test]
    fn password_entry_for_ctrl_o_retriggers_connect() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ctrl_o_pending_target = Some(filar_core::SshTarget {
            name: "srv".into(),
            host: "h".into(),
            port: 22,
            user: "u".into(),
            auth: filar_core::SshAuth::Password { password: None },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: Vec::new(),
        });
        app.mode = AppMode::PasswordInput;
        app.input = "test-pw".to_string();
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.pending_ssh_password.is_some());
        assert!(
            app.ctrl_o_needs_connect,
            "ctrl_o_needs_connect must be set for runner"
        );
        assert_eq!(app.mode, AppMode::Normal);
        assert!(
            app.ctrl_o_pending_target.is_some(),
            "pending target consumed by runner, not app"
        );
    }

    // ── Ctrl+S save session overlay tests (#232) ─────────────────────

    #[test]
    fn ctrl_s_opens_save_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.save_overlay_visible, "Ctrl+S must open save overlay");
        assert_eq!(app.save_progress, 0, "save_progress must reset to 0");
        assert!(app.save_error.is_none(), "save_error must be cleared");
    }

    #[test]
    fn ctrl_s_russian_layout_opens_save_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Char('ы'), KeyModifiers::CONTROL));
        assert!(app.save_overlay_visible, "Ctrl+ы must open save overlay");
    }

    #[test]
    fn esc_closes_save_overlay() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.save_overlay_visible);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.save_overlay_visible, "Esc must close save overlay");
    }

    #[test]
    fn keys_blocked_when_save_overlay_visible() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.save_overlay_visible = true;
        app.save_progress = 50;
        // Any non-Esc key must be ignored and not reset progress.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.save_overlay_visible,
            "overlay must stay visible on non-Esc key"
        );
        assert_eq!(
            app.save_progress, 50,
            "progress must not reset on non-Esc key"
        );
        // Esc must close.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.save_overlay_visible);
    }

    #[test]
    fn repeated_ctrl_s_while_save_overlay_visible_does_not_reset() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.save_overlay_visible = true;
        app.save_progress = 75;
        // Second Ctrl+S must be blocked by the guard, not reset state.
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.save_overlay_visible, "overlay must stay visible");
        assert_eq!(
            app.save_progress, 75,
            "progress must not reset on repeated Ctrl+S"
        );
    }

    #[test]
    fn ctrl_s_clears_save_error() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.save_error = Some("previous error".into());
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(
            app.save_error.is_none(),
            "save_error must be cleared on open"
        );
    }

    #[test]
    fn ctrl_s_respects_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        // Ctrl+S in Thinking mode must be a no-op.
        app.mode = AppMode::Thinking;
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(
            !app.save_overlay_visible,
            "Ctrl+S must not open overlay in Thinking mode"
        );
    }

    // ── Session-save export helpers (#234) ────────────────────────────

    #[test]
    fn slugify_replaces_special_chars() {
        let s = slugify("user@host:22");
        assert_eq!(s, "user-host-22", "slug must replace @ and : with dashes");
    }

    #[test]
    fn slugify_collapses_consecutive_nonalphanum() {
        let s = slugify("a@#b");
        assert_eq!(
            s, "a-b",
            "consecutive special chars must collapse to one dash"
        );
    }

    #[test]
    fn slugify_limits_length() {
        let s = "a".repeat(100);
        let slug = slugify(&s);
        assert!(slug.len() <= 80, "slug must be at most 80 chars");
    }

    #[tokio::test]
    async fn generate_save_filename_has_correct_format() {
        let name = generate_save_filename(
            "my-server",
            &Some("root@10.0.0.5:22".into()),
            &[],
            std::path::Path::new("."),
        )
        .await;
        assert!(
            name.starts_with("root-10.0.0.5-22.") && name.ends_with(".md"),
            "expected slug.date.time.md format, got: {name}"
        );
        assert!(!name.contains(' '), "filename must not contain spaces");
    }

    #[tokio::test]
    async fn generate_save_filename_includes_topic_slug() {
        let msgs = vec![ChatBlock::User("fix nginx timeout on prod".into())];
        let name = generate_save_filename("local", &None, &msgs, std::path::Path::new(".")).await;
        assert!(
            name.starts_with("local.fix-nginx-timeout-on-prod."),
            "expected host.topic.ts.md, got: {name}"
        );
        assert!(name.ends_with(".md"));
    }

    #[tokio::test]
    async fn generate_save_filename_omits_empty_topic() {
        let msgs = vec![ChatBlock::System("connected".into())];
        let name = generate_save_filename("local", &None, &msgs, std::path::Path::new(".")).await;
        // No empty `..` segment — host.date.time.md
        assert!(
            name.starts_with("local.") && name.ends_with(".md"),
            "system-only session must omit topic: {name}"
        );
        assert!(
            !name.contains("local.."),
            "must not leave empty topic segment: {name}"
        );
        // After host slug: immediately the date (YYYY-…), not a topic word.
        let after_host = name.strip_prefix("local.").unwrap();
        assert!(
            after_host
                .as_bytes()
                .get(..4)
                .is_some_and(|b| b.iter().all(u8::is_ascii_digit)),
            "expected date after host when no topic, got: {name}"
        );
    }

    // ── Per-target export folders (#400) ─────────────────────────────

    /// Drive one Ctrl+S save to completion and return the `Done` payload.
    async fn run_save_to_completion(app: &mut App) -> String {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.save_tx = Some(tx);
        app.start_save();
        loop {
            match rx.recv().await.expect("save task must report progress") {
                SaveProgress::Done(name) => return name,
                SaveProgress::Error(e) => panic!("save failed: {e}"),
                _ => {}
            }
        }
    }

    // ── Fleet restore (#442) ────────────────────────────────────────

    fn saved_fleet(group: &str, hosts: &[&str]) -> filar_core::Session {
        filar_core::Session {
            id: "1790000000-fleet1".into(),
            timestamp: "2026-09-19 10:00:00".into(),
            target: format!("fleet:{group}"),
            llm_profile: None,
            messages: vec![
                ChatBlock::User("which kernel?".into()),
                ChatBlock::Agent("web-2 differs.".into()),
            ],
            folded_history: Vec::new(),
            input_history: vec!["which kernel?".into()],
            tokens_in: 120,
            tokens_out: 40,
            cost_usd: None,
            per_profile: HashMap::new(),
            last_served_model: None,
            model_per_profile: HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: Some(filar_core::FleetSnapshot {
                group: group.into(),
                targets: hosts
                    .iter()
                    .map(|name| filar_core::FleetTarget::Ssh(fleet_target(name, &[])))
                    .collect(),
            }),
            kube: None,
            winrm: None,
            net: None,
            db: None,
        }
    }

    fn fleet_names(app: &App) -> Vec<String> {
        app.fleet()
            .expect("fleet open")
            .members()
            .iter()
            .map(|m| m.name().to_string())
            .collect()
    }

    fn kube_fleet_group(selector: Option<&str>) -> filar_core::HostGroup {
        filar_core::HostGroup {
            name: "web-prod".into(),
            kube: Some(filar_core::KubeGroup {
                clusters: vec!["prod-eu".into(), "prod-us".into()],
                namespace: "shop".into(),
                selector: selector.map(str::to_string),
            }),
            ..Default::default()
        }
    }

    fn saved_pod(cluster: &str, pod: &str) -> filar_core::FleetTarget {
        filar_core::FleetTarget::KubePod(filar_core::KubePodRef {
            cluster: cluster.into(),
            namespace: "shop".into(),
            pod: pod.into(),
            container: "main".into(),
        })
    }

    #[test]
    fn empty_kubernetes_fleets_keep_their_member_kind() {
        let pods =
            filar_core::FleetOperation::from_targets(&kube_fleet_group(Some("app=web")), &[]);
        let clusters = filar_core::FleetOperation::from_targets(&kube_fleet_group(None), &[]);
        assert_eq!(fleet_radius_kind(&pods), FleetRadiusKind::Pods);
        assert_eq!(fleet_radius_kind(&clusters), FleetRadiusKind::Clusters);
    }

    #[test]
    fn failed_kubernetes_discovery_can_be_retried_by_reselecting_the_group() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.host_groups = vec![kube_fleet_group(Some("app=web"))];
        assert!(app.enter_fleet("web-prod"));
        let first = app.take_pending_kube_fleets().remove(0);
        let failed_session = first.session_id;
        app.fail_kube_fleet(
            first.session_id,
            first.connection_id,
            "API unavailable".into(),
        );
        assert!(app.messages.iter().any(|message| matches!(
            message,
            ChatBlock::Error(text) if text.contains("Ctrl+O") && text.contains("retry")
        )));

        assert!(app.enter_fleet("web-prod"));
        let retry = app.take_pending_kube_fleets().remove(0);
        assert!(retry.discover);
        assert_ne!(retry.session_id, failed_session);
        assert_ne!(retry.connection_id, first.connection_id);
    }

    #[test]
    fn explain_mode_uses_kubernetes_member_nouns_in_the_radius() {
        let mut app = App::new("local".into(), CommandConfirmMode::Explain);
        let pods = filar_core::FleetOperation::from_targets(
            &kube_fleet_group(Some("app=web")),
            &[saved_pod("prod-eu", "web-a"), saved_pod("prod-us", "web-c")],
        );
        app.active_session_mut().fleet = Some(pods);
        assert_eq!(
            app.with_fleet_radius("Inspect pods".into()),
            "Inspect pods (runs on 2 pods: prod-eu/shop/web-a/main, prod-us/shop/web-c/main)"
        );

        let clusters = filar_core::FleetOperation::from_targets(
            &kube_fleet_group(None),
            &[filar_core::FleetTarget::KubeCluster(
                filar_core::KubeScopeRef {
                    cluster: "prod-eu".into(),
                    namespace: "shop".into(),
                },
            )],
        );
        app.active_session_mut().fleet = Some(clusters);
        assert_eq!(
            app.with_fleet_radius("Inspect cluster".into()),
            "Inspect cluster (runs on 1 cluster: prod-eu/shop)"
        );
    }

    #[test]
    fn a_kubernetes_fleet_restores_exact_saved_members_without_discovery() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.host_groups = vec![kube_fleet_group(Some("app=web"))];
        app.kube_clusters = ["prod-eu", "prod-us"]
            .into_iter()
            .map(|name| filar_core::KubeCluster {
                name: name.into(),
                context: name.into(),
                ..Default::default()
            })
            .collect();
        let saved_targets = vec![saved_pod("prod-eu", "web-a"), saved_pod("prod-us", "web-c")];
        let mut saved = saved_fleet("web-prod", &[]);
        saved.fleet.as_mut().expect("fleet snapshot").targets = saved_targets.clone();

        assert!(app.restore_fleet(saved));
        assert!(app.in_kube_fleet());
        let requests = app.take_pending_kube_fleets();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(!request.discover, "restore must not rediscover pods");
        let restored: Vec<_> = request
            .operation
            .members()
            .iter()
            .map(|member| member.target().clone())
            .collect();
        assert_eq!(restored, saved_targets);
        assert!(app.complete_kube_fleet(
            request.session_id,
            request.connection_id,
            &request.operation,
        ));

        let snapshot = app.fleet_snapshot().expect("fleet snapshot");
        assert_eq!(snapshot.targets, saved_targets);
        assert!(app.messages.iter().any(|message| matches!(
            message,
            ChatBlock::System(text)
                if text.contains("members from the session, not from current selectors")
        )));
    }

    #[test]
    fn a_fleet_session_restores_with_its_saved_composition() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            fleet_target("web-1", &["web"]),
            fleet_target("web-2", &["web"]),
        ];
        app.host_groups = vec![filar_core::HostGroup {
            name: "web".into(),
            match_tags: vec!["web".into()],
            ..Default::default()
        }];

        assert!(app.restore_fleet(saved_fleet("web", &["web-1", "web-2"])));
        assert!(app.in_fleet());
        assert_eq!(fleet_names(&app), ["web-1", "web-2"]);
        assert!(matches!(app.messages.first(), Some(ChatBlock::User(q)) if q == "which kernel?"));
        assert_eq!(app.tokens_in, 120, "the dialogue's own counters come back");
        assert!(app.fleet_missing.is_empty());
    }

    #[test]
    fn changed_tags_do_not_change_the_restored_composition() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        // Since the save: web-2 lost the tag, web-3 gained it.
        app.ssh_targets = vec![
            fleet_target("web-1", &["web"]),
            fleet_target("web-2", &[]),
            fleet_target("web-3", &["web"]),
        ];
        app.host_groups = vec![filar_core::HostGroup {
            name: "web".into(),
            match_tags: vec!["web".into()],
            ..Default::default()
        }];

        app.restore_fleet(saved_fleet("web", &["web-1", "web-2"]));
        assert_eq!(fleet_names(&app), ["web-1", "web-2"]);
        assert!(app
            .messages
            .iter()
            .any(|m| matches!(m, ChatBlock::System(t) if t.contains("not from current tags"))));

        // Entering the group afresh is what follows today's tags.
        app.exit_fleet();
        app.enter_fleet("web");
        assert_eq!(fleet_names(&app), ["web-1", "web-3"]);
    }

    #[test]
    fn a_host_gone_from_the_config_is_named_not_dropped() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![fleet_target("web-1", &["web"])];
        // The group itself is gone too: the fleet still restores.
        app.restore_fleet(saved_fleet("web", &["web-1", "web-7"]));

        assert_eq!(fleet_names(&app), ["web-1"]);
        assert_eq!(app.fleet_missing, ["web-7"]);
        let said = |needle: &str| {
            app.messages
                .iter()
                .any(|m| matches!(m, ChatBlock::System(t) if t.contains(needle)))
        };
        assert!(said("No longer in the config, not asked: web-7"));
        assert!(said("Group web is no longer in the config"));

        // Saving again keeps the vanished host in the composition.
        let snapshot = app
            .active_session()
            .fleet_snapshot()
            .expect("fleet session");
        let names: Vec<_> = snapshot
            .targets
            .iter()
            .map(filar_core::FleetTarget::name)
            .collect();
        assert_eq!(names, ["web-1", "web-7"]);
        assert_eq!(snapshot.group, "web");
        assert_eq!(
            app.active_session().fleet_saved_id.as_deref(),
            Some("1790000000-fleet1")
        );
    }

    #[tokio::test]
    async fn the_export_of_a_restored_fleet_names_the_hosts_the_config_lost() {
        let base =
            std::env::temp_dir().join(format!("filar_export_restored_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![fleet_target("web-1", &["web"])];
        app.save_dir = Some(base.clone());
        app.restore_fleet(saved_fleet("web", &["web-7", "web-1"]));

        let done = run_save_to_completion(&mut app).await;
        let text = tokio::fs::read_to_string(base.join(&done))
            .await
            .expect("export written");
        assert!(text.contains("| web-7 | no longer in config |"), "{text}");
        assert!(
            text.find("| web-7 |") < text.find("| web-1 |"),
            "the saved order holds in the export too:\n{text}"
        );
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn only_the_unfilled_occurrence_of_a_duplicate_name_is_gone() {
        let base = std::env::temp_dir().join(format!("filar_export_dup_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        // One target named `dup` left, two saved occurrences.
        app.ssh_targets = vec![fleet_target("dup", &["web"])];
        app.save_dir = Some(base.clone());
        app.restore_fleet(saved_fleet("web", &["dup", "dup"]));

        let done = run_save_to_completion(&mut app).await;
        let text = tokio::fs::read_to_string(base.join(&done))
            .await
            .expect("export written");
        assert_eq!(
            text.matches("| dup | no longer in config |").count(),
            1,
            "{text}"
        );
        assert_eq!(text.matches("| dup | not asked yet |").count(), 1, "{text}");
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn a_restore_tightens_the_confirm_gate_but_never_loosens_it() {
        let mut stricter = saved_fleet("web", &["web-1"]);
        stricter.confirm_mode = Some(CommandConfirmMode::Always);
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.ssh_targets = vec![fleet_target("web-1", &["web"])];
        app.restore_fleet(stricter);
        assert_eq!(
            app.active_session().confirm_mode,
            CommandConfirmMode::Always
        );

        let mut looser = saved_fleet("web", &["web-1"]);
        looser.confirm_mode = Some(CommandConfirmMode::Never);
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![fleet_target("web-1", &["web"])];
        app.restore_fleet(looser);
        assert_eq!(
            app.active_session().confirm_mode,
            CommandConfirmMode::Always
        );
    }

    #[test]
    fn a_vanished_host_keeps_its_place_in_the_saved_order() {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![
            fleet_target("web-1", &["web"]),
            fleet_target("web-2", &["web"]),
        ];
        app.restore_fleet(saved_fleet("web", &["web-7", "web-1", "web-2"]));
        assert_eq!(fleet_names(&app), ["web-1", "web-2"]);
        let snapshot = app
            .active_session()
            .fleet_snapshot()
            .expect("fleet session");
        let names: Vec<_> = snapshot
            .targets
            .iter()
            .map(filar_core::FleetTarget::name)
            .collect();
        assert_eq!(names, ["web-7", "web-1", "web-2"], "order survives a save");
    }

    // ── Fleet export (#441) ─────────────────────────────────────────

    #[test]
    fn hostile_group_names_cannot_escape_the_save_dir() {
        let base = std::path::Path::new("exports");
        for name in [
            "..",
            "../../etc",
            "..\\..\\Windows",
            "CON",
            ".",
            "  ",
            "///",
            "",
            "a/../../b",
        ] {
            let segment = fleet_export_dir_name(name);
            let path = base.join(&segment);
            let parts: Vec<_> = path.components().collect();
            assert_eq!(parts.len(), 2, "group {name:?} gave {segment:?}");
            assert!(
                matches!(parts[1], std::path::Component::Normal(_)),
                "group {name:?} gave a non-normal component {segment:?}"
            );
            assert!(path.starts_with(base));
        }
        assert_eq!(fleet_export_dir_name("web"), "web");
    }

    // ── Audit journal viewer (#700) ─────────────────────────────

    fn audit_key(app: &mut App, code: crossterm::event::KeyCode) {
        app.handle_key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    fn audit_tmp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "filar-audit-app-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn write_audit_journal(dir: &std::path::Path, session: &str) {
        use filar_core::audit::{AuditDecision, AuditDecisionSource, AuditRecord, AuditTarget};
        let mut w = filar_core::AuditWriter::new(dir);
        for (decision, cmd) in [
            (AuditDecision::Approved, "uptime"),
            (AuditDecision::Denied, "rm -rf /srv"),
        ] {
            let mut r = AuditRecord::new(
                session,
                AuditTarget { kind: "ssh".into(), name: "web-1".into(), host: None, tags: vec![] },
                cmd,
                decision,
                AuditDecisionSource::User,
            );
            r.ts = "2026-01-02T03:04:05Z".into();
            r.run_id = Some("run-test".into());
            w.append(&r, None).unwrap();
        }
    }

    #[test]
    fn f1_then_a_opens_the_viewer_and_esc_closes_it() {
        let dir = audit_tmp_dir("open");
        write_audit_journal(&dir, "1");
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.audit_dir = Some(dir.clone());
        audit_key(&mut app, crossterm::event::KeyCode::F(1));
        assert!(app.help_overlay_visible);
        audit_key(&mut app, crossterm::event::KeyCode::Char('a'));
        assert!(!app.help_overlay_visible, "help closes behind the viewer");
        let view = app.audit_view.as_ref().expect("viewer open");
        assert_eq!(view.records.len(), 2, "no runner channel: synchronous load");
        assert!(!view.loading);
        // F1 closes the viewer too; Esc as well.
        audit_key(&mut app, crossterm::event::KeyCode::F(1));
        assert!(app.audit_view.is_none());
        app.open_audit_view();
        audit_key(&mut app, crossterm::event::KeyCode::Esc);
        assert!(app.audit_view.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn viewer_keys_cycle_decision_and_edit_the_target_filter() {
        let dir = audit_tmp_dir("keys");
        write_audit_journal(&dir, "1");
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.audit_dir = Some(dir.clone());
        app.open_audit_view();
        audit_key(&mut app, crossterm::event::KeyCode::Char('d'));
        assert_eq!(
            app.audit_view.as_ref().unwrap().decision,
            Some(filar_core::audit::AuditDecision::Approved)
        );
        audit_key(&mut app, crossterm::event::KeyCode::Char('d'));
        assert_eq!(
            app.audit_view.as_ref().unwrap().decision,
            Some(filar_core::audit::AuditDecision::Denied)
        );
        assert_eq!(app.audit_view.as_ref().unwrap().filtered().len(), 1);
        // Target filter: t opens the input, Esc cancels without applying.
        audit_key(&mut app, crossterm::event::KeyCode::Char('t'));
        audit_key(&mut app, crossterm::event::KeyCode::Char('x'));
        audit_key(&mut app, crossterm::event::KeyCode::Esc);
        let view = app.audit_view.as_ref().unwrap();
        assert!(view.target_input.is_none() && view.target_query.is_empty());
        audit_key(&mut app, crossterm::event::KeyCode::Char('t'));
        for c in ['w', 'e', 'b'] {
            audit_key(&mut app, crossterm::event::KeyCode::Char(c));
        }
        audit_key(&mut app, crossterm::event::KeyCode::Enter);
        let view = app.audit_view.as_ref().unwrap();
        assert_eq!(view.target_query, "web");
        assert!(view.target_input.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn viewer_export_writes_a_separate_file_and_never_touches_the_journal() {
        let dir = audit_tmp_dir("export");
        write_audit_journal(&dir, "1");
        let journal_before = std::fs::read_to_string(dir.join("audit-2026-01-02.jsonl")).unwrap();
        let out = audit_tmp_dir("exportout");
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.audit_dir = Some(dir.clone());
        app.save_dir = Some(out.clone());
        app.open_audit_view();
        audit_key(&mut app, crossterm::event::KeyCode::Char('e'));
        let view = app.audit_view.as_ref().unwrap();
        let status = view.export_status.as_deref().expect("export status");
        assert!(status.starts_with("Exported:"), "{status}");
        let exports: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(exports.len(), 1, "one separate export file");
        let data = std::fs::read_to_string(&exports[0]).unwrap();
        assert_eq!(data.lines().count(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.join("audit-2026-01-02.jsonl")).unwrap(),
            journal_before,
            "the journal is read-only"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&out);
    }

    #[tokio::test]
    async fn ctrl_s_export_appends_the_journal_link_and_session_tail() {
        let dir = audit_tmp_dir("ctrls");
        let base = audit_tmp_dir("ctrlsout");
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        let sid = app.sessions[app.active].id.0.to_string();
        write_audit_journal(&dir, &sid);
        write_audit_journal(&dir, "other-session");
        app.audit_dir = Some(dir.clone());
        app.audit_run_id = Some("run-test".into());
        app.save_dir = Some(base.clone());
        app.runbook_enabled = false;
        let done = run_save_to_completion(&mut app).await;
        let text = tokio::fs::read_to_string(base.join(&done))
            .await
            .expect("export written");
        assert!(text.contains("## Audit journal"), "{text}");
        assert!(text.contains(&dir.display().to_string()), "links the directory");
        // Both sessions journaled the same commands: exactly one copy may
        // appear — the other session's records must stay out.
        assert_eq!(text.matches("rm -rf /srv").count(), 1, "{text}");
        assert_eq!(text.matches("uptime").count(), 1, "{text}");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn stale_viewer_results_are_discarded_by_generation() {
        let dir = audit_tmp_dir("stale");
        write_audit_journal(&dir, "1");
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.audit_dir = Some(dir.clone());
        app.open_audit_view();
        let generation = app.audit_view.as_ref().unwrap().generation;
        assert_eq!(app.audit_view.as_ref().unwrap().records.len(), 2);
        // A load from an earlier opening must not replace the records.
        app.apply_audit_view_msg(crate::audit_view::AuditViewMsg::Loaded {
            generation: generation - 1,
            records: Vec::new(),
            error: None,
        });
        assert_eq!(app.audit_view.as_ref().unwrap().records.len(), 2);
        // An export result from an earlier opening must not land either.
        app.audit_view.as_mut().unwrap().exporting = true;
        app.apply_audit_view_msg(crate::audit_view::AuditViewMsg::Exported {
            generation: generation - 1,
            result: Ok("stale-path".into()),
        });
        let view = app.audit_view.as_ref().unwrap();
        assert!(view.exporting, "the current export is still in flight");
        assert!(view.export_status.is_none());
        // The current generation still applies normally.
        app.apply_audit_view_msg(crate::audit_view::AuditViewMsg::Exported {
            generation,
            result: Ok("fresh-path".into()),
        });
        let view = app.audit_view.as_ref().unwrap();
        assert!(!view.exporting);
        assert_eq!(view.export_status.as_deref(), Some("Exported: fresh-path"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fleet_summary_names_every_host_with_its_state() {
        use filar_agent::fleet_result::HostState;
        use filar_agent::fleet_view::{FleetView, GroupRole, ViewDropped, ViewGroup};

        let members: Vec<String> = ["web-1", "web-2", "web-3", "db-1", "win-1", "app-1", "app-2"]
            .map(String::from)
            .to_vec();
        let skipped = vec![("app-1".to_string(), "no password".to_string())];
        let op = filar_core::FleetOperation::open(
            &filar_core::HostGroup::default(),
            &[] as &[filar_core::SshTarget],
        );
        let view = FleetView {
            canary: None,
            config_diff: None,
            operation: op.id(),
            source: op.id(),
            command: "uname -r".into(),
            headline: "operation #3: 3 of 6 hosts answered, 1 did not answer".into(),
            groups: vec![
                ViewGroup {
                    hosts: vec!["web-1".into(), "web-2".into()],
                    sample: "6.1.0 SAMPLE-OUTPUT".into(),
                    role: GroupRole::Baseline,
                    exits: vec![Some(0), Some(0)],
                },
                ViewGroup {
                    hosts: vec!["web-3".into()],
                    sample: "5.15.0".into(),
                    role: GroupRole::Differs,
                    exits: vec![Some(0)],
                },
            ],
            dropped: vec![
                ViewDropped {
                    host: "db-1".into(),
                    state: HostState::NoContact,
                    exit_code: None,
                    reason: None,
                },
                ViewDropped {
                    host: "win-1".into(),
                    state: HostState::NotApplicable,
                    exit_code: None,
                    reason: None,
                },
                ViewDropped {
                    host: "app-1".into(),
                    state: HostState::Skipped,
                    exit_code: None,
                    reason: None,
                },
                ViewDropped {
                    host: "app-2".into(),
                    state: HostState::Cancelled,
                    exit_code: None,
                    reason: None,
                },
            ],
        };

        let md = fleet_summary_markdown("web", &members, &skipped, &[], Some(&view), None);
        assert!(md.contains("## Fleet: web"), "{md}");
        assert!(md.contains("Last operation: `uname -r`"), "{md}");
        for row in [
            "| web-1 | ok |",
            "| web-2 | ok |",
            "| web-3 | differs |",
            "| db-1 | no contact |",
            "| win-1 | n/a |",
            "| app-1 | skipped |",
            "| app-2 | cancelled |",
        ] {
            assert!(md.contains(row), "missing {row:?} in:\n{md}");
        }
        assert!(
            !md.contains("SAMPLE-OUTPUT"),
            "host output is not part of the summary"
        );

        // A canary write (#705): the canary's verdict above the table and
        // in its row, not "skipped"; no host output.
        let mut canary_view = view.clone();
        canary_view.canary = Some(filar_agent::fleet_canary::CanaryReport {
            host: "app-1".into(),
            command: "uname -r".into(),
            stdout: "SAMPLE-OUTPUT".into(),
            stderr: String::new(),
            exit_code: Some(0),
            before: None,
            after: None,
            expected_after: None,
            diff: None,
            snapshot_matched: None,
            verdict: filar_agent::fleet_canary::CanaryVerdict::Passed,
        });
        let md = fleet_summary_markdown("web", &members, &skipped, &[], Some(&canary_view), None);
        assert!(md.contains("Canary write: Canary app-1: passed (exit 0)."), "{md}");
        assert!(md.contains("| app-1 | canary, passed (exit 0) |"), "{md}");
        assert!(!md.contains("SAMPLE-OUTPUT"), "{md}");

        // Before any operation every host is still listed.
        let md = fleet_summary_markdown("web", &members, &skipped, &[], None, None);
        assert!(md.contains("No command has been run"), "{md}");
        assert!(md.contains("| app-1 | skipped (no password) |"), "{md}");
        assert!(md.contains("| web-1 | not asked yet |"), "{md}");
        assert_eq!(md.matches("\n| ").count(), members.len() + 1, "{md}");
    }

    #[test]
    fn a_summary_saved_mid_operation_says_what_its_states_are() {
        use filar_agent::fleet_view::FleetStatus;
        let view = test_fleet_view();
        let members: Vec<String> = ["web-1", "web-2", "web-3"].map(String::from).to_vec();
        let later = filar_core::FleetOperation::open(
            &filar_core::HostGroup::default(),
            &[] as &[filar_core::SshTarget],
        )
        .id();
        let status = |operation, running| FleetStatus {
            operation,
            answering: 1,
            total: 3,
            running,
            canary: false,
        };
        let md = |view: Option<&filar_agent::fleet_view::FleetView>, status: FleetStatus| {
            fleet_summary_markdown("web", &members, &[], &[], view, Some(&status))
        };

        // A later operation, running or cancelled and not reported yet: the
        // view is the earlier one's.
        for running in [true, false] {
            let text = md(Some(&view), status(later, running));
            assert!(text.contains("from the operation before it"), "{text}");
        }
        // The view's own operation, still running: its states are partial.
        let text = md(Some(&view), status(view.operation, true));
        assert!(text.contains("may be incomplete"), "{text}");
        assert!(!text.contains("before it"), "{text}");
        // Nothing reported yet: there is no earlier operation to speak of.
        let text = md(None, status(later, true));
        assert!(text.contains("no operation has reported"), "{text}");
        assert!(!text.contains("before it"), "{text}");
        // Finished without reporting: said, and "no command ran" is not.
        let text = md(None, status(later, false));
        assert!(
            text.contains("ended without reporting any host's state"),
            "{text}"
        );
        assert!(!text.contains("No command has been run"), "{text}");
        // Finished and reported: no caveat.
        let text = md(Some(&view), status(view.operation, false));
        assert!(!text.contains("had not finished"), "{text}");
    }

    #[test]
    fn a_hostile_host_name_cannot_forge_a_table_row() {
        let members = vec!["evil | ok |\n| web-9".to_string()];
        let md = fleet_summary_markdown("web", &members, &[], &[], None, None);
        assert!(
            md.contains("| evil \\| ok \\| \\| web-9 | not asked yet |"),
            "{md}"
        );
    }

    #[tokio::test]
    async fn ctrl_s_in_the_fleet_saves_one_file_under_the_group_folder() {
        let base = std::env::temp_dir().join(format!("filar_export_fleet_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = test_fleet_app(test_fleet_view());
        app.save_dir = Some(base.clone());
        let done = run_save_to_completion(&mut app).await;
        let filename = done
            .strip_prefix("web/")
            .unwrap_or_else(|| panic!("Done must name the group folder, got: {done}"));
        let file = base.join("web").join(filename);
        let text = tokio::fs::read_to_string(&file)
            .await
            .expect("export written");
        assert!(text.contains("## Fleet: web"), "{text}");
        for row in ["| web-1 | ok |", "| web-2 | ok |", "| web-3 | differs |"] {
            assert!(text.contains(row), "missing {row:?} in:\n{text}");
        }
        // One file, no per-host subfolders.
        let mut entries = tokio::fs::read_dir(base.join("web")).await.unwrap();
        let mut count = 0;
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(entry.file_type().await.unwrap().is_file());
            count += 1;
        }
        assert_eq!(count, 1);
        assert!(!tokio::fs::try_exists(base.join("local"))
            .await
            .unwrap_or(false));

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn hostile_aliases_cannot_escape_the_save_dir() {
        let base = std::path::Path::new("exports");
        let ssh = Some("root@10.0.0.5".to_string());
        for alias in [
            "..",
            "../../etc",
            "..\\..\\Windows",
            "CON",
            ".",
            "  ",
            "///",
            "",
            "***",
        ] {
            let segment = export_dir_name(alias, &ssh);
            assert!(
                !segment.is_empty(),
                "alias {alias:?} gave an empty folder name"
            );
            assert!(
                !segment.contains('/') && !segment.contains('\\'),
                "alias {alias:?} leaked a separator into {segment:?}"
            );
            assert!(
                segment != "." && segment != "..",
                "alias {alias:?} kept a dot-name {segment:?}"
            );
            // Exactly one normal component directly below the export root.
            let joined = base.join(&segment);
            assert_eq!(
                joined.parent(),
                Some(base),
                "alias {alias:?} must stay one level below save_dir, got {joined:?}"
            );
        }
    }

    #[test]
    fn folder_name_falls_back_when_nothing_survives() {
        // `.`, `..` and other all-dot or all-symbol names trim to nothing.
        for alias in [".", "..", "...", "  ", "///", "***", ""] {
            assert_eq!(sanitize_dir_segment(alias), "target", "alias {alias:?}");
        }
        // Trailing dots are invalid directory names on NTFS and are stripped.
        assert_eq!(sanitize_dir_segment("prod."), "prod");
        assert_eq!(sanitize_dir_segment("prod.."), "prod");
        assert_eq!(sanitize_dir_segment("prod-web"), "prod-web");
    }

    #[test]
    fn windows_reserved_names_are_escaped_in_folder_names() {
        assert_eq!(sanitize_dir_segment("CON"), "CON_");
        assert_eq!(sanitize_dir_segment("nul"), "nul_");
        assert_eq!(sanitize_dir_segment("COM1"), "COM1_");
        // Reserved even with an extension — and the escape must break the
        // stem itself, not trail the whole name (a `lpt9.log_` folder would
        // still resolve to the `lpt9` device on Windows).
        assert_eq!(sanitize_dir_segment("lpt9.log"), "lpt9_.log");
        // Lookalikes are not reserved.
        assert_eq!(sanitize_dir_segment("console"), "console");
        assert_eq!(sanitize_dir_segment("com10"), "com10");
    }

    #[test]
    fn local_tabs_share_one_local_folder() {
        assert_eq!(export_dir_name("local-1", &None), "local");
        assert_eq!(export_dir_name("local", &None), "local");
        let ssh = Some("root@10.0.0.5".to_string());
        assert_eq!(export_dir_name("prod-web", &ssh), "prod-web");
        assert_eq!(export_dir_name("SSH2", &ssh), "SSH2");
        // A hostile SSH alias is sanitized, not used raw.
        assert_eq!(export_dir_name("..", &ssh), "target");
    }

    #[tokio::test]
    async fn ctrl_s_export_lands_in_the_per_target_subfolder() {
        let base = std::env::temp_dir().join(format!("filar_export_dir_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("root@10.0.0.5".into());
        app.save_dir = Some(base.clone());

        let done = run_save_to_completion(&mut app).await;
        let filename = done
            .strip_prefix("prod-web/")
            .unwrap_or_else(|| panic!("Done must name the target folder, got: {done}"));
        let file = base.join("prod-web").join(filename);
        assert!(
            tokio::fs::try_exists(&file).await.unwrap_or(false),
            "export must be written to {file:?}"
        );
        // The export root itself stays clean — no flat .md files (#400).
        assert!(
            !tokio::fs::try_exists(base.join(filename))
                .await
                .unwrap_or(false),
            "export must not land flat in the export root"
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn local_tabs_export_into_the_local_folder() {
        let base = std::env::temp_dir().join(format!("filar_export_local_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        // A local tab: no ssh_info, `local-1` display name (#400).
        let mut app = App::new("local-1".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());

        let done = run_save_to_completion(&mut app).await;
        let filename = done
            .strip_prefix("local/")
            .unwrap_or_else(|| panic!("Done must name the local folder, got: {done}"));
        let file = base.join("local").join(filename);
        assert!(
            tokio::fs::try_exists(&file).await.unwrap_or(false),
            "export must be written to {file:?}"
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn save_collision_within_the_target_folder_gets_a_suffix() {
        let base = std::env::temp_dir().join(format!("filar_save_suffix_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;
        let ssh = Some("root@10.0.0.5".to_string());
        let dir = base.join(export_dir_name("db-replica", &ssh));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let msgs = vec![ChatBlock::User("disk full on replica".into())];

        // The stem carries a one-second timestamp, so the pair is retried if a
        // second boundary fell between the two calls — that looks like a
        // fresh, non-colliding name rather than a bug.
        let mut last = (String::new(), String::new());
        let mut suffixed = false;
        for _ in 0..5 {
            let first = generate_save_filename("db-replica", &ssh, &msgs, &dir).await;
            tokio::fs::write(dir.join(&first), "occupied")
                .await
                .unwrap();
            let second = generate_save_filename("db-replica", &ssh, &msgs, &dir).await;
            let ok = first
                .strip_suffix(".md")
                .is_some_and(|stem| second == format!("{stem}-1.md"));
            last = (first, second);
            if ok {
                suffixed = true;
                break;
            }
        }
        assert!(
            suffixed,
            "a colliding name must get the -1 suffix, last pair: {last:?}"
        );
        // The resolution happened inside the target folder, not the root.
        assert!(dir.starts_with(&base));

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn explain_transcript_lands_in_the_target_folder() {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.sessions[0].ssh_info = Some("root@10.0.0.5".into());
        app.save_dir = Some(std::path::PathBuf::from("exports"));

        app.toggle_explain_mode();
        let path = app.sessions[0]
            .transcript_path
            .clone()
            .expect("F2 must create the transcript path");
        let expected_parent = std::path::Path::new("exports").join("prod-web");
        assert_eq!(
            path.parent(),
            Some(expected_parent.as_path()),
            "transcript must sit in the per-target folder"
        );
    }

    // ── Runbook beside the Ctrl+S export (#401) ──────────────────────

    /// A command block; only `approved: true` means it actually ran.
    fn command_block(command: &str, approved: bool) -> ChatBlock {
        ChatBlock::Command {
            command: command.into(),
            explanation: "explain".into(),
            output: approved.then(|| "ok".to_string()),
            tool: None,
            approved,
        }
    }

    #[tokio::test]
    async fn ctrl_s_arms_a_runbook_from_the_snapshot_the_export_uses() {
        let base = std::env::temp_dir().join(format!("filar_runbook_arm_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        // An SSH tab: the folder comes from the target name (#400).
        app.sessions[0].ssh_info = Some("root@10.0.0.5".into());
        app.sessions[0].llm_profile = Some("glm".into());
        app.push_message(command_block("systemctl restart nginx", true));

        let done = run_save_to_completion(&mut app).await;
        assert!(
            done.starts_with("prod-web/"),
            "export goes to the target folder, got {done}"
        );

        // Asked for, not armed, until the user answers (#481).
        assert!(app.runbook_armed.is_none(), "no runbook before the answer");
        let armed = app
            .runbook_offer
            .as_ref()
            .expect("Ctrl+S must offer a runbook");
        assert_eq!(armed.session_id, app.sessions[0].id);
        assert!(
            armed.fleet.is_none(),
            "an ordinary tab's runbook is the single-host one"
        );
        assert_eq!(
            armed.profile, "glm",
            "the runbook uses the session's profile"
        );
        assert_eq!(armed.target_dir, base.join("prod-web"));
        assert_eq!(armed.session_name, "prod-web");
        // Folded from the same full history the `.md` was written from (#379).
        let md = messages_to_markdown(&armed.messages, &armed.session_name, &armed.ssh_info);
        assert!(
            md.contains("systemctl restart nginx"),
            "snapshot must carry the session"
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn ctrl_s_in_the_fleet_arms_a_group_runbook_with_every_host_to_scrub() {
        let base = std::env::temp_dir().join(format!("filar_runbook_fleet_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = test_fleet_app(test_fleet_view());
        app.save_dir = Some(base.clone());
        app.push_message(command_block("uname -r", true));
        run_save_to_completion(&mut app).await;

        let armed = app
            .runbook_offer
            .as_ref()
            .expect("Ctrl+S in the fleet offers a runbook too");
        let ids = armed
            .fleet
            .as_ref()
            .expect("a fleet runbook carries the hosts to scrub");
        for host in ["web-1", "web-2", "web-3", "web-1.example", "web-3.example"] {
            assert!(
                ids.hosts.iter().any(|h| h == host),
                "{host} must be scrubbed"
            );
        }
        assert!(
            ids.users.iter().any(|u| u == "ops"),
            "accounts are scrubbed too"
        );
        assert_eq!(
            armed.target_dir,
            base.join("web"),
            "beside the group's export (#441)"
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn a_restored_fleet_runbook_scrubs_the_hosts_the_config_lost() {
        let base =
            std::env::temp_dir().join(format!("filar_runbook_restored_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![fleet_target("web-1", &["web"])];
        app.save_dir = Some(base.clone());
        app.restore_fleet(saved_fleet("web", &["web-1", "web-7"]));
        app.push_message(command_block("uname -r", true));
        run_save_to_completion(&mut app).await;

        let ids = app
            .runbook_offer
            .as_ref()
            .and_then(|a| a.fleet.as_ref())
            .expect("fleet runbook offered");
        assert!(
            ids.hosts.iter().any(|h| h == "web-7"),
            "a vanished host is scrubbed too"
        );
        assert!(ids.hosts.iter().any(|h| h == "web-1"));
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    /// Ctrl+S on a tab with an executed command, the save channel kept open
    /// so what the app sends after the export can be observed (#481).
    fn app_saving_a_session_with_commands(
        base: &std::path::Path,
    ) -> (App, tokio::sync::mpsc::UnboundedReceiver<SaveProgress>) {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.to_path_buf());
        app.push_message(command_block("systemctl restart nginx", true));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.save_tx = Some(tx);
        (app, rx)
    }

    async fn wait_for_done(rx: &mut tokio::sync::mpsc::UnboundedReceiver<SaveProgress>) -> String {
        loop {
            match rx.recv().await.expect("save task must report progress") {
                SaveProgress::Done(name) => return name,
                SaveProgress::Error(e) => panic!("save failed: {e}"),
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn y_after_the_export_asks_the_runner_to_start_the_runbook() {
        let base = std::env::temp_dir().join(format!("filar_runbook_y_{}", std::process::id()));
        let (mut app, mut rx) = app_saving_a_session_with_commands(&base);
        app.start_save();
        assert!(app.runbook_offer.is_some(), "the overlay asks");
        // The export does not wait for the answer.
        let md = wait_for_done(&mut rx).await;
        app.runbook_offer_md = Some(md.clone()); // what the runner does on Done

        app.handle_key(key_event(crossterm::event::KeyCode::Char('y')));
        assert!(app.runbook_offer.is_none());
        assert!(app.runbook_armed.is_some(), "y arms the captured job");
        match rx.try_recv() {
            Ok(SaveProgress::RunbookRequested(name)) => assert_eq!(name, md),
            other => panic!(
                "expected RunbookRequested, got {:?}",
                other.map(|_| "another event")
            ),
        }
        assert!(
            app.save_overlay_visible,
            "the overlay stays to show the runbook"
        );
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn y_before_the_export_finishes_leaves_the_start_to_done() {
        let base =
            std::env::temp_dir().join(format!("filar_runbook_y_early_{}", std::process::id()));
        let (mut app, mut rx) = app_saving_a_session_with_commands(&base);
        app.start_save();
        // Russian layout: н is y.
        app.handle_key(key_event(crossterm::event::KeyCode::Char('н')));
        assert!(app.runbook_armed.is_some());
        wait_for_done(&mut rx).await;
        assert!(
            !matches!(rx.try_recv(), Ok(SaveProgress::RunbookRequested(_))),
            "Done starts it; no second request"
        );
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn n_t_and_esc_save_only_the_session() {
        use crossterm::event::KeyCode;
        for (answer, closes) in [
            (KeyCode::Char('n'), false),
            (KeyCode::Char('т'), false),
            (KeyCode::Esc, true),
        ] {
            let base = std::env::temp_dir().join(
                format!("filar_runbook_no_{}_{:?}", std::process::id(), answer)
                    .replace(['(', ')', '\'', ' '], ""),
            );
            let (mut app, mut rx) = app_saving_a_session_with_commands(&base);
            app.start_save();
            app.handle_key(key_event(answer));
            assert!(app.runbook_offer.is_none(), "{answer:?} answers");
            assert!(
                app.runbook_armed.is_none(),
                "{answer:?}: no runbook is armed"
            );
            assert_eq!(app.save_overlay_visible, !closes, "{answer:?}");
            let md = wait_for_done(&mut rx).await;
            assert!(md.ends_with(".md"), "the session is still saved: {md}");
            let _ = tokio::fs::remove_dir_all(&base).await;
        }
    }

    #[tokio::test]
    async fn no_question_without_commands_or_with_runbooks_off() {
        let base = std::env::temp_dir().join(format!("filar_runbook_noq_{}", std::process::id()));
        // No executed command: the job is armed straight away and skipped.
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        app.push_message(command_block("rm -rf /tmp/x", false));
        run_save_to_completion(&mut app).await;
        assert!(
            app.runbook_offer.is_none(),
            "nothing to fold — nothing to ask"
        );

        // `save_runbook = false`: neither question nor job.
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        app.runbook_enabled = false;
        app.push_message(command_block("systemctl restart nginx", true));
        run_save_to_completion(&mut app).await;
        assert!(app.runbook_offer.is_none() && app.runbook_armed.is_none());

        // A runbook already generating: saved without one, no question.
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        app.runbook_state = Some(RunbookState::Generating);
        app.push_message(command_block("systemctl restart nginx", true));
        run_save_to_completion(&mut app).await;
        assert!(app.runbook_offer.is_none() && app.runbook_armed.is_none());
        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn explain_transcript_save_never_arms_a_runbook() {
        let base =
            std::env::temp_dir().join(format!("filar_runbook_silent_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = App::new("prod-web".into(), CommandConfirmMode::Explain);
        app.save_dir = Some(base.clone());
        app.sessions[0].transcript_path = Some(base.join("prod-web").join("t.md"));
        app.push_message(command_block("df -h", true));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.save_tx = Some(tx);

        app.save_transcript_silent();
        loop {
            match rx
                .recv()
                .await
                .expect("silent save must report its outcome")
            {
                SaveProgress::TranscriptDone(..) => break,
                other => {
                    panic!("the silent path must send nothing but TranscriptDone, got {other:?}")
                }
            }
        }

        // The silent save does no network work: no runbook job is armed
        // (the only thing that starts an LLM call) and no status appears.
        assert!(
            app.runbook_armed.is_none(),
            "the silent path must not arm a runbook"
        );
        assert!(
            app.runbook_state.is_none(),
            "and must not touch the overlay status"
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn take_runbook_job_skips_a_session_without_executed_commands() {
        let mut app = App::new("local-1".into(), CommandConfirmMode::Always);
        // Small talk and a denied command — nothing was run, nothing to fold.
        app.sessions[0]
            .messages
            .push(ChatBlock::User("привет".into()));
        app.sessions[0]
            .messages
            .push(command_block("rm -rf /", false));
        app.runbook_armed = Some(RunbookArmed {
            safety: Default::default(),
            session_id: app.sessions[0].id,
            target_dir: std::path::PathBuf::from("exports/local"),
            messages: app.sessions[0].messages.clone(),
            session_name: "local-1".into(),
            ssh_info: None,
            profile: "glm".into(),
            fleet: None,
        });

        assert!(
            app.take_runbook_job().is_none(),
            "no executed commands — no LLM call"
        );
        assert_eq!(app.runbook_state, Some(RunbookState::Skipped));
        assert!(
            app.runbook_armed.is_none(),
            "the job is consumed either way"
        );
        let last = app.sessions[0]
            .messages
            .last()
            .expect("skip must be explained");
        match last {
            ChatBlock::System(text) => {
                assert!(text.contains("no executed commands"), "got: {text}")
            }
            other => panic!("expected a system note, got {other:?}"),
        }
    }

    #[test]
    fn take_runbook_job_accepts_a_session_with_an_approved_command() {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.sessions[0]
            .messages
            .push(command_block("systemctl restart nginx", true));
        app.runbook_armed = Some(RunbookArmed {
            safety: Default::default(),
            session_id: app.sessions[0].id,
            target_dir: std::path::PathBuf::from("exports/prod-web"),
            messages: app.sessions[0].messages.clone(),
            session_name: "prod-web".into(),
            ssh_info: None,
            profile: "glm".into(),
            fleet: None,
        });

        let job = app
            .take_runbook_job()
            .expect("an approved command must pass the gate");
        assert_eq!(job.profile, "glm");
        assert_eq!(job.messages.len(), 2, "greeting + command");
        assert_eq!(
            app.runbook_state, None,
            "the runner owns the state once the job is taken"
        );
    }

    #[tokio::test]
    async fn runbook_is_not_armed_when_disabled() {
        let base = std::env::temp_dir().join(format!("filar_runbook_off_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        app.runbook_enabled = false;
        app.push_message(command_block("uptime", true));

        // The export still happens — the setting only turns off the LLM part.
        let _ = run_save_to_completion(&mut app).await;
        assert!(
            app.runbook_armed.is_none(),
            "save_runbook = false must not call the LLM"
        );
        assert!(app.runbook_state.is_none());

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[tokio::test]
    async fn a_second_export_does_not_arm_while_a_runbook_is_generating() {
        let base = std::env::temp_dir().join(format!("filar_runbook_busy_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        app.push_message(command_block("uptime", true));
        app.runbook_state = Some(RunbookState::Generating);

        let _ = run_save_to_completion(&mut app).await;
        assert!(app.runbook_armed.is_none(), "one generation at a time");
        assert_eq!(
            app.runbook_state,
            Some(RunbookState::Generating),
            "the in-flight runbook keeps its status through the new save"
        );
        let last = app.sessions[0]
            .messages
            .last()
            .expect("must explain the omission");
        match last {
            ChatBlock::System(text) => {
                assert!(text.contains("already being generated"), "got: {text}")
            }
            other => panic!("expected a system note, got {other:?}"),
        }

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn ctrl_z_cancels_an_in_flight_runbook() {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        let token = tokio_util::sync::CancellationToken::new();
        app.runbook_cancel = Some(token.clone());
        app.runbook_state = Some(RunbookState::Generating);
        // The user has moved to another tab: the note is owed to the
        // session whose runbook was stopped, not to the active one.
        app.new_tab();

        app.cancel_work();

        assert!(token.is_cancelled(), "Ctrl+Z must abort the request itself");
        assert!(app.runbook_cancel.is_none(), "the token is consumed");
        assert_eq!(
            app.runbook_state,
            Some(RunbookState::Generating),
            "the state settles when the task acknowledges the stop, not here"
        );

        app.finish_runbook_cancelled(sid);

        assert_eq!(app.runbook_state, Some(RunbookState::Cancelled));
        let last = app.sessions[0]
            .messages
            .last()
            .expect("cancellation must be visible");
        match last {
            ChatBlock::System(text) => {
                assert!(text.contains("Runbook generation cancelled"), "got: {text}");
                assert!(text.contains("export is saved"), "the .md is kept: {text}");
            }
            other => panic!("expected a system note, got {other:?}"),
        }
        assert!(
            matches!(app.sessions[1].messages.last().unwrap(), ChatBlock::System(s) if s.contains("Connected to")),
            "the active tab stays untouched"
        );
    }

    #[tokio::test]
    async fn a_new_save_clears_a_stale_runbook_status() {
        // A Failed/Skipped/Cancelled from the previous export must not sit
        // in the next overlay: the new save is a new story. `Generating`
        // is the one survivor — that runbook is still in flight, and the
        // one-at-a-time guard reads this very field (review follow-up).
        let base = std::env::temp_dir().join(format!("filar_runbook_stale_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&base).await;

        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        app.save_dir = Some(base.clone());
        app.runbook_enabled = false;
        app.runbook_state = Some(RunbookState::Failed);

        let _ = run_save_to_completion(&mut app).await;

        assert_eq!(
            app.runbook_state, None,
            "stale status must not leak into the new save"
        );

        let _ = tokio::fs::remove_dir_all(&base).await;
    }

    #[test]
    fn finish_runbook_reports_the_path_and_charges_the_call() {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        // The user has since switched tabs; the cost must still land on the
        // session that made the call, and the note in its feed.
        app.new_tab();
        app.finish_runbook(
            sid,
            Ok("prod-web/db-2026.runbook.md".into()),
            Some(filar_agent::TokenUsage {
                prompt_tokens: Some(1200),
                completion_tokens: Some(300),
                total_tokens: Some(1500),
                cost: Some(0.0042),
            }),
            "glm".into(),
        );

        assert_eq!(app.runbook_state, Some(RunbookState::Saved));
        assert_eq!(app.sessions[0].tokens_in, 1200);
        assert_eq!(app.sessions[0].tokens_out, 300);
        assert!((app.sessions[0].cost_usd.unwrap() - 0.0042).abs() < 1e-9);
        assert_eq!(app.sessions[0].per_profile["glm"].tokens_in, 1200);
        match app.sessions[0].messages.last().unwrap() {
            ChatBlock::System(text) => {
                assert!(
                    text.contains("Runbook saved to prod-web/db-2026.runbook.md"),
                    "got: {text}"
                )
            }
            other => panic!("expected a system note, got {other:?}"),
        }
        assert!(
            matches!(app.sessions[1].messages.last().unwrap(), ChatBlock::System(s) if s.contains("Connected to")),
            "the other tab stays untouched"
        );
    }

    #[test]
    fn finish_runbook_failure_names_the_reason_and_keeps_the_export() {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        let sid = app.sessions[0].id;
        app.runbook_state = Some(RunbookState::Generating);
        app.runbook_cancel = Some(tokio_util::sync::CancellationToken::new());
        app.finish_runbook(
            sid,
            Err("provider timeout".into()),
            Some(filar_agent::TokenUsage {
                prompt_tokens: Some(100),
                completion_tokens: Some(0),
                total_tokens: Some(100),
                cost: None,
            }),
            "glm".into(),
        );

        assert_eq!(app.runbook_state, Some(RunbookState::Failed));
        assert!(
            app.runbook_cancel.is_none(),
            "the in-flight token is cleared"
        );
        assert_eq!(
            app.sessions[0].tokens_in, 100,
            "a billed failure is still billed"
        );
        match app.sessions[0].messages.last().unwrap() {
            ChatBlock::System(text) => {
                assert!(text.contains("provider timeout"), "got: {text}");
                assert!(text.contains("export is saved"), "the .md is kept: {text}");
            }
            other => panic!("expected a system note, got {other:?}"),
        }
    }

    #[test]
    fn finish_runbook_for_a_vanished_tab_settles_the_state_only() {
        let mut app = App::new("prod-web".into(), CommandConfirmMode::Always);
        // A tab closed while its runbook was generating: the file (if it was
        // written) stays, and nothing panics over the missing session.
        app.finish_runbook(
            SessionId::next(),
            Ok("local/x.runbook.md".into()),
            None,
            "glm".into(),
        );
        assert_eq!(app.runbook_state, Some(RunbookState::Saved));
    }

    #[test]
    fn topic_slug_from_first_user_message() {
        let msgs = vec![
            ChatBlock::System("hi".into()),
            ChatBlock::User("Check /etc/passwd".into()),
        ];
        assert_eq!(
            topic_slug_from_messages(&msgs).as_deref(),
            Some("Check-etc-passwd")
        );
        assert!(topic_slug_from_messages(&[]).is_none());
    }

    #[test]
    fn topic_slug_keeps_cyrillic() {
        let msgs = vec![ChatBlock::User("проверь nginx на проде".into())];
        let slug = topic_slug_from_messages(&msgs).expect("slug");
        assert!(
            slug.contains("проверь") || slug.contains("nginx"),
            "expected Cyrillic/latin topic, got: {slug}"
        );
        assert!(!slug.is_empty());
    }

    #[test]
    fn topic_slug_pure_cyrillic_not_empty() {
        let msgs = vec![ChatBlock::User("проверь конфиг сервера".into())];
        let slug = topic_slug_from_messages(&msgs).expect("pure Cyrillic must yield topic");
        assert!(
            slug.chars().any(|c| c.is_alphabetic() && !c.is_ascii()),
            "expected non-ASCII letters in slug, got: {slug}"
        );
        let name = export_filename_stem("local", &None, &msgs);
        assert!(
            name.contains(&slug),
            "stem must include Cyrillic topic: {name}"
        );
        assert!(!name.contains(".."), "no empty topic gap: {name}");
    }

    #[test]
    fn topic_slug_emoji_only_uses_hash_fallback() {
        let msgs = vec![ChatBlock::User("🔥🚀".into())];
        let slug = topic_slug_from_messages(&msgs).expect("emoji-only must not omit topic");
        assert!(
            slug.starts_with("msg-"),
            "expected msg-<hash> fallback, got: {slug}"
        );
    }

    #[test]
    fn transcript_filename_includes_topic_slug() {
        let msgs = vec![ChatBlock::User("fix nginx timeout on prod".into())];
        let name = transcript_filename("local", &None, &msgs);
        assert!(
            name.starts_with("local.fix-nginx-timeout-on-prod."),
            "expected host.topic.ts.md, got: {name}"
        );
        assert!(name.ends_with(".md"));
    }

    #[test]
    fn messages_to_markdown_covers_all_block_types() {
        let blocks = vec![
            ChatBlock::User("hello".into()),
            ChatBlock::Agent("hi".into()),
            ChatBlock::Command {
                command: "ls".into(),
                explanation: "list".into(),
                output: Some("f.txt".into()),
                approved: true,
                tool: None,
            },
            ChatBlock::Error("fail".into()),
            ChatBlock::System("started".into()),
        ];
        let md = messages_to_markdown(&blocks, "test", &Some("u@h:22".into()));
        assert!(md.contains("**You:** hello"), "must render User block");
        assert!(md.contains("**Agent:** hi"), "must render Agent block");
        assert!(md.contains("**$ ls**"), "must render Command block");
        assert!(md.contains("f.txt"), "must render command output");
        assert!(md.contains("**Error:** fail"), "must render Error block");
        assert!(md.contains("*started*"), "must render System block");
    }

    #[test]
    fn export_preserves_original_emoji_in_command_output() {
        let output = "✅ a\n📄 b\n✔️ c\n👍🏽 d\n👨\u{200d}💻 e";
        let blocks = vec![ChatBlock::Command {
            command: "printf emoji".into(),
            explanation: String::new(),
            output: Some(output.into()),
            approved: true,
            tool: None,
        }];
        let md = messages_to_markdown(&blocks, "test", &None);
        assert!(md.contains(output), "export must not contain display placeholders: {md}");
        assert!(!md.contains("· a"));
    }

    #[test]
    fn start_save_sets_overlay_without_tx() {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.save_tx = None;
        app.start_save();
        assert!(app.save_overlay_visible, "start_save must open overlay");
        assert_eq!(app.save_progress, 0, "save_progress must reset");
        assert!(app.save_error.is_none(), "save_error must clear");
        assert!(app.save_in_flight, "save_in_flight must be set");
        // Second call must be blocked by save_in_flight guard.
        app.save_overlay_visible = false;
        app.save_progress = 99;
        app.start_save();
        assert!(!app.save_overlay_visible, "second start_save must be no-op");
        assert_eq!(
            app.save_progress, 99,
            "state must not reset on blocked call"
        );
        // finish_save must allow a new save.
        app.finish_save();
        assert!(!app.save_in_flight, "finish_save must clear the flag");
    }

    // ── F2 Explain mode toggle tests ───────────────────────────────────

    #[test]
    fn f2_toggles_explain_mode() {
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);

        // Press F2 → should switch to Explain.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);

        // Press F2 again → should switch back to Allowlist.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn f2_toggles_off_when_session_starts_in_explain() {
        // Session starts in Explain (e.g. from config.toml) — prev_confirm_mode
        // must default to Allowlist so F2 can toggle it off.
        let mut app = App::new("test".into(), CommandConfirmMode::Explain);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);

        // Press F2 → should switch to Allowlist (not back to Explain).
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.confirm_mode, CommandConfirmMode::Allowlist);

        // Press F2 again → should switch back to Explain.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);
    }

    #[test]
    fn f2_aborts_pending_confirm() {
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.pending_confirm = Some(PendingConfirm::new("ls".into(), "list".into(), false, tx));
        app.mode = AppMode::Confirming;
        app.awaiting_confirmation = true;
        app.confirm_button_areas = vec![
            (Rect::new(0, 0, 10, 3), true),
            (Rect::new(0, 0, 10, 3), false),
        ];
        app.hovered_button = Some(true);

        // Press F2 → should abort the pending confirmation.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));

        // Confirmation should be cleared and denied.
        assert!(
            app.pending_confirm.is_none(),
            "pending_confirm must be cleared"
        );
        assert_eq!(
            app.mode,
            AppMode::Thinking,
            "mode should return to Thinking"
        );
        assert!(
            !rx.try_recv().unwrap(),
            "respond_to should have received false (denied)"
        );

        // All confirmation UI state must be cleared — stale hit-areas must not
        // consume subsequent clicks.
        assert!(
            !app.awaiting_confirmation,
            "awaiting_confirmation must be cleared"
        );
        assert!(
            app.confirm_button_areas.is_empty(),
            "confirm_button_areas must be cleared"
        );
        assert!(
            app.hovered_button.is_none(),
            "hovered_button must be cleared"
        );

        // A system message about cancellation should be present.
        assert!(
            app.messages
                .iter()
                .any(|m| matches!(m, ChatBlock::System(s) if s.contains("cancelled"))),
            "a system message about cancellation should be present"
        );

        // Mode should have toggled to Explain.
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);
    }

    #[test]
    fn f2_in_interactive_mode_does_not_go_to_terminal() {
        let mut app = make_interactive_app();
        // make_interactive_app uses Always mode.
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        // Press F2 in interactive mode.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));

        // F2 should be intercepted — no terminal input should be produced.
        assert!(
            app.pending_term_input.is_none(),
            "F2 must not be sent to terminal in interactive mode"
        );

        // Mode should have toggled to Explain.
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);
    }

    #[test]
    fn tab_switch_syncs_confirm_mode() {
        let mut app = App::new("tab1".into(), CommandConfirmMode::Allowlist);
        app.new_tab(); // Creates tab2, makes it active (index 1)
        assert_eq!(app.active, 1);

        // Switch back to tab 1.
        app.prev_tab(); // active = 0
        assert_eq!(app.active, 0);

        // Toggle Explain on tab 1.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(app.confirm_mode, CommandConfirmMode::Explain);

        // Switch to tab 2 — app.confirm_mode should reflect tab 2's mode (Allowlist).
        app.next_tab();
        assert_eq!(
            app.confirm_mode,
            CommandConfirmMode::Allowlist,
            "tab switch must sync confirm_mode"
        );

        // Switch back to tab 1 — should be Explain again.
        app.prev_tab();
        assert_eq!(
            app.confirm_mode,
            CommandConfirmMode::Explain,
            "switching back should restore Explain"
        );
    }

    // ── Auto-transcript tests ───────────────────────────────────────────

    #[test]
    fn transcript_filename_has_correct_format() {
        let name = transcript_filename("my-server", &Some("root@10.0.0.5:22".into()), &[]);
        assert!(
            name.starts_with("root-10.0.0.5-22.") && name.ends_with(".md"),
            "expected slug.date.time.md format, got: {name}"
        );
        assert!(!name.contains(' '), "filename must not contain spaces");
        // Verify format: slug.date.time.md — at least 3 dots.
        let dot_count = name.chars().filter(|&c| c == '.').count();
        assert!(
            dot_count >= 3,
            "expected at least 3 dots (slug.date.time.md), got {dot_count} dots in: {name}"
        );
    }

    #[test]
    fn save_transcript_silent_noop_without_path() {
        let mut app = App::new("test".into(), CommandConfirmMode::Explain);
        // transcript_path is None by default — save should be a no-op.
        app.save_transcript_silent();
        assert!(
            !app.sessions[0].transcript_saving,
            "transcript_saving must not be set without path"
        );
    }

    #[test]
    fn save_transcript_silent_skips_when_save_in_flight() {
        let mut app = App::new("test".into(), CommandConfirmMode::Explain);
        app.sessions[0].transcript_path = Some(std::path::PathBuf::from("/tmp/test.md"));
        app.save_in_flight = true;
        app.save_transcript_silent();
        assert!(
            !app.sessions[0].transcript_saving,
            "must skip when save_in_flight is true"
        );
    }

    #[test]
    fn save_transcript_silent_skips_when_already_saving() {
        let mut app = App::new("test".into(), CommandConfirmMode::Explain);
        app.sessions[0].transcript_path = Some(std::path::PathBuf::from("/tmp/test.md"));
        app.sessions[0].transcript_saving = true;
        app.save_transcript_silent();
        // Should not reset the flag or spawn another task.
        assert!(
            app.sessions[0].transcript_saving,
            "must skip when transcript_saving is already true"
        );
    }

    #[test]
    fn toggle_explain_creates_transcript_path() {
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);
        assert!(
            app.sessions[0].transcript_path.is_none(),
            "transcript_path must start as None"
        );

        // Press F2 to enter Explain mode.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));

        // transcript_path should now be set.
        assert!(
            app.sessions[0].transcript_path.is_some(),
            "transcript_path must be set on entering Explain"
        );

        // A system message with the path should be in the feed.
        assert!(
            app.messages.iter().any(|m| matches!(m, ChatBlock::System(s) if s.contains("Safe mode") && s.contains("Transcript:"))),
            "feed should contain safe mode activation with transcript path"
        );
    }

    #[test]
    fn toggle_explain_creates_new_file_each_entry() {
        let mut app = App::new("test".into(), CommandConfirmMode::Allowlist);

        // Enter Explain — first file created.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        let path1 = app.sessions[0].transcript_path.clone();
        assert!(
            path1.is_some(),
            "transcript_path must be set on first entry"
        );

        // Exit Explain — path should be cleared.
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(
            app.sessions[0].transcript_path.is_none(),
            "transcript_path must be cleared on exit"
        );

        // Wait 1 second so the new file gets a different timestamp.
        std::thread::sleep(std::time::Duration::from_secs(1));

        // Re-enter Explain — new file created (different path).
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        ));
        let path2 = app.sessions[0].transcript_path.clone();
        assert!(path2.is_some(), "transcript_path must be set on re-entry");
        assert_ne!(path1, path2, "each F2 entry must create a new file");
    }

    #[test]
    fn messages_to_markdown_includes_explanation_and_denied() {
        let blocks = vec![
            ChatBlock::Command {
                command: "ls".into(),
                explanation: "List files to diagnose disk usage".into(),
                output: Some("file.txt".into()),
                approved: true,
                tool: None,
            },
            ChatBlock::Command {
                command: "rm -rf /tmp".into(),
                explanation: "Clean temp files".into(),
                output: None,
                approved: false,
                tool: None,
            },
        ];
        let md = messages_to_markdown(&blocks, "test", &None);
        // Explanation rendered as blockquote.
        assert!(
            md.contains("> List files to diagnose disk usage"),
            "must include explanation"
        );
        // Approved command — no *(denied)* marker.
        assert!(
            md.contains("**$ ls**\n"),
            "approved command must be rendered"
        );
        // Denied command — has *(denied)* marker.
        assert!(
            md.contains("**$ rm -rf /tmp** *(denied)*"),
            "denied command must have *(denied)* marker"
        );
    }

    #[test]
    fn session_initial_message_has_no_mode() {
        let app = App::new("test-server".into(), CommandConfirmMode::Explain);
        let first_msg = &app.messages[0];
        assert!(
            matches!(first_msg, ChatBlock::System(s) if s == "Connected to: test-server"),
            "initial message must be 'Connected to: {{name}}' without Mode"
        );
    }

    #[test]
    fn messages_to_markdown_date_has_timezone_offset() {
        let blocks = vec![ChatBlock::User("hi".into())];
        let md = messages_to_markdown(&blocks, "test", &None);
        // Date line must match "YYYY-MM-DD HH:MM:SS ±HH:MM" format.
        let date_line = md.lines().find(|l| l.starts_with("Date:"));
        assert!(date_line.is_some(), "must have Date line");
        let date_line = date_line.unwrap();
        let rest = date_line.strip_prefix("Date: ").expect("Date line");
        assert!(
            chrono::DateTime::parse_from_str(rest, "%Y-%m-%d %H:%M:%S %:z").is_ok(),
            "Date line must contain timezone offset (YYYY-MM-DD HH:MM:SS ±HH:MM): {date_line}"
        );
    }

    // ── File panels (Ctrl+G, #535) ─────────────────────────────────────

    fn ctrl_key_event(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::CONTROL,
        )
    }

    fn code_key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    fn app_with_targets_and_group() -> App {
        let mut app = App::new("test".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![make_ssh_target("web1"), make_ssh_target("db1")];
        app.host_groups = vec![filar_core::HostGroup {
            name: "all".into(),
            match_tags: vec!["web".into()],
            ..Default::default()
        }];
        app
    }

    #[test]
    fn ctrl_g_on_a_local_tab_opens_panels_and_asks_for_the_right_host() {
        use crate::file_panels::{PanelSource, Side};
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('g'));
        let fp = app.file_panels.as_ref().expect("panels open");
        assert_eq!(fp.left.source, Some(PanelSource::Local));
        assert_eq!(fp.right.source, None);
        assert!(app.host_select_visible);
        assert_eq!(app.host_select_for_panel, Some(Side::Right));
        // The panel overlay offers hosts only: no fleet groups.
        assert!(app.host_select_rows().iter().all(|r| !matches!(
            r,
            HostSelectRow::Group { .. } | HostSelectRow::GroupsHeader { .. }
        )));
    }

    #[test]
    fn choosing_a_panel_host_does_not_touch_the_tab() {
        use crate::file_panels::{PanelSource, Side};
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('п')); // Ctrl+G, Russian layout
        app.handle_key(code_key(crossterm::event::KeyCode::Down)); // local -> web1
        app.handle_key(code_key(crossterm::event::KeyCode::Enter));
        assert!(!app.host_select_visible);
        assert_eq!(app.host_select_for_panel, None);
        assert!(!app.ctrl_o_needs_connect, "the tab must not switch hosts");
        assert!(app.connecting.is_none());
        let fp = app.file_panels.as_ref().expect("panels open");
        assert_eq!(fp.right.source, Some(PanelSource::Target(0)));
        assert_eq!(fp.active, Side::Right);
    }

    #[test]
    fn a_filtered_panel_overlay_picks_the_host_on_the_row() {
        use crate::file_panels::PanelSource;
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('g')); // overlay for the right panel
                                             // Search hides `local` and `web1`: the only row left is `db1`.
        press(&mut app, 'd');
        press(&mut app, 'b');
        app.handle_key(code_key(crossterm::event::KeyCode::Enter));
        let fp = app.file_panels.as_ref().expect("panels open");
        assert_eq!(fp.right.source, Some(PanelSource::Target(1)));
    }

    #[test]
    fn ctrl_o_inside_panels_picks_the_active_panel_and_esc_resets_the_purpose() {
        use crate::file_panels::Side;
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('g'));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc)); // close overlay
        assert!(!app.host_select_visible);
        assert_eq!(app.host_select_for_panel, None);
        assert!(app.file_panels.is_some(), "panels stay open");
        app.handle_key(code_key(crossterm::event::KeyCode::Tab)); // -> Left
        app.handle_key(ctrl_key_event('o'));
        assert!(app.host_select_visible);
        assert_eq!(app.host_select_for_panel, Some(Side::Left));
    }

    #[test]
    fn panels_take_keys_and_close_with_esc_or_ctrl_g() {
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('g'));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc)); // overlay
                                                                  // Typing does not reach the agent input while the panels are open.
        press(&mut app, 'x');
        assert!(app.input.is_empty(), "input: {:?}", app.input);
        app.handle_key(code_key(crossterm::event::KeyCode::Esc));
        assert!(app.file_panels.is_none());
        app.handle_key(ctrl_key_event('g'));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc));
        app.handle_key(ctrl_key_event('g'));
        assert!(app.file_panels.is_none());
    }

    #[test]
    fn ctrl_g_is_only_for_the_agent_prompt() {
        let mut app = app_with_targets_and_group();
        app.mode = AppMode::Thinking;
        app.handle_key(ctrl_key_event('g'));
        assert!(app.file_panels.is_none());
    }

    #[test]
    fn plain_ctrl_o_still_offers_groups_after_panels() {
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('g'));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc));
        app.handle_key(ctrl_key_event('o'));
        assert_eq!(app.host_select_for_panel, None);
        assert!(app
            .host_select_rows()
            .iter()
            .any(|r| matches!(r, HostSelectRow::Group { .. })));
    }

    /// In the panels F3 views a file, outside it lists the sessions (#823);
    /// the wheel and a paste stay in the viewer.
    #[test]
    fn f3_belongs_to_the_panels_while_they_are_open() {
        use crossterm::event::{KeyCode, MouseEvent, MouseEventKind};
        let mut app = app_ready_to_copy();
        app.handle_key(code_key(KeyCode::F(3)));
        assert!(!app.session_select_visible);
        let viewer = |app: &App| app.file_panels.as_ref().and_then(|fp| fp.viewer.clone());
        assert_eq!(viewer(&app).expect("viewer").path, "/src/a.txt");
        let text = "line\n".repeat(100);
        if let Some(v) = app.file_panels.as_mut().and_then(|fp| fp.viewer.as_mut()) {
            v.state = crate::file_viewer::ViewState::Ready(std::sync::Arc::new(
                crate::file_viewer::Document::new(text.into_bytes(), 500, false, false),
            ));
        }
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 1,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(viewer(&app).expect("viewer").top, 3);
        app.paste_text("pasted");
        assert!(app.input.is_empty(), "nothing lands in the hidden input");
        // A password prompt over an open search line takes the paste alone.
        app.handle_key(code_key(KeyCode::Char('/')));
        if let Some(fp) = app.file_panels.as_mut() {
            let generation = fp.right.generation;
            fp.apply(crate::file_panels::PanelEvent::NeedSecret {
                side: crate::file_panels::Side::Right,
                generation,
                target: make_ssh_target("web1"),
                retry: false,
            });
        }
        app.paste_text("pass-word\n");
        let fp = app.file_panels.as_mut().expect("panels");
        assert_eq!(fp.prompt.take().expect("prompt").typed_len(), 9);
        assert_eq!(viewer(&app).expect("viewer").search_input.as_deref(), Some(""));
        assert!(app.input.is_empty());
        app.handle_key(code_key(KeyCode::Esc)); // the search line
        app.handle_key(code_key(KeyCode::F(3)));
        assert!(viewer(&app).is_none() && app.file_panels.is_some());
        app.handle_key(code_key(KeyCode::Esc));
        assert!(app.file_panels.is_none());
        app.handle_key(code_key(KeyCode::F(3)));
        assert!(app.session_select_visible);
    }

    /// Keys that mean something else outside belong to the text while a file
    /// is edited, and a copy's question waits (#825).
    #[test]
    fn the_editor_takes_f2_pastes_and_letters_from_a_copy_question() {
        use crossterm::event::KeyCode;
        let mut app = app_ready_to_copy();
        app.handle_key(code_key(KeyCode::F(5)));
        app.handle_key(code_key(KeyCode::Enter));
        app.handle_key(code_key(KeyCode::F(4)));
        let generation = app.file_panels.as_ref().and_then(|fp| fp.editor.as_ref()).expect("editor").1.generation;
        if let Some(fp) = app.file_panels.as_mut() {
            fp.apply(crate::file_panels::PanelEvent::EditLoaded {
                generation,
                host: String::new(),
                result: Ok(crate::file_editor::FileBytes(b"".as_slice().into())),
            });
        }
        let id = app.file_copies[0].id;
        app.ask_copy_overwrite(id, "/dst/a.txt".into());
        app.copy_requests.clear();
        app.handle_key(code_key(KeyCode::Char('a')));
        app.paste_text("b\nc");
        // Under the help window the text is out of sight.
        app.handle_key(code_key(KeyCode::F(1)));
        app.paste_text("unseen");
        app.handle_key(code_key(KeyCode::Esc));
        assert!(app.copy_requests.is_empty(), "the letter did not answer");
        assert!(app.input.is_empty());
        let mode = app.confirm_mode;
        app.handle_key(code_key(KeyCode::F(2)));
        assert_eq!(app.confirm_mode, mode, "F2 saves here");
        let editor = |app: &App| app.file_panels.as_ref().and_then(|fp| fp.editor.clone());
        let (_, e) = editor(&app).expect("editor");
        assert_eq!(e.buffer().expect("open").to_bytes(), b"ab\nc");
        assert!(e.dialog.is_some());
        app.handle_key(code_key(KeyCode::Esc));
        app.handle_key(code_key(KeyCode::Esc));
        app.handle_key(code_key(KeyCode::Char('n')));
        assert!(editor(&app).is_none());
        assert!(app.copy_question_due(), "asked once the editor is closed");
    }

    // ── Copy from the file panels (#536) ───────────────────────────────

    /// Panels open: left local `/src` with `a.txt` under the cursor,
    /// right `web1:/dst`.
    fn app_ready_to_copy() -> App {
        use crate::file_panels::{PanelEvent, PanelSource, Side};
        use filar_transport::{DirEntry, EntryKind, Metadata, PathStyle};
        let mut app = app_with_targets_and_group();
        app.handle_key(ctrl_key_event('g'));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc)); // host overlay
        let fp = app.file_panels.as_mut().expect("panels");
        let file = DirEntry {
            name: "a.txt".into(),
            metadata: Metadata {
                kind: EntryKind::File,
                size: 5,
                modified: None,
                mode: None,
            },
        };
        for (side, source, label, path, entries) in [
            (Side::Left, PanelSource::Local, "local", "/src", vec![file]),
            (Side::Right, PanelSource::Target(0), "web1", "/dst", vec![]),
        ] {
            fp.set_source(side, source, None);
            let generation = fp.panel(side).generation;
            fp.apply(PanelEvent::Opened {
                side,
                generation,
                label: label.into(),
                style: PathStyle::Posix,
                read_only: false,
                prod: false,
            });
            fp.apply(PanelEvent::Listed {
                side,
                generation,
                path: path.into(),
                result: Ok(entries),
            });
        }
        fp.requests.clear();
        fp.active = Side::Left;
        fp.left.cursor = 1; // a.txt
        app
    }

    #[test]
    fn a_confirmed_copy_starts_once_and_shows_in_ctrl_j() {
        use crate::file_panels::CopyRequest;
        let mut app = app_ready_to_copy();
        app.handle_key(code_key(crossterm::event::KeyCode::F(5)));
        assert!(
            app.copy_requests.is_empty(),
            "nothing starts before the answer"
        );
        app.handle_key(code_key(crossterm::event::KeyCode::Enter));
        assert!(matches!(
            app.copy_requests.as_slice(),
            [CopyRequest::Start { id: 1, .. }]
        ));
        assert!(app.running_copy().is_some());
        assert!(app.operations.iter().any(|op| op.id == "copy-1"));
        // A second copy while one runs is refused with a notice.
        app.copy_requests.clear();
        app.handle_key(code_key(crossterm::event::KeyCode::F(5)));
        app.handle_key(code_key(crossterm::event::KeyCode::Enter));
        assert!(app.copy_requests.is_empty());
        assert!(app
            .file_panels
            .as_ref()
            .and_then(|fp| fp.notice.as_deref())
            .is_some_and(|n| n.contains("already running")));
        // Ctrl+Z cancels it.
        app.handle_key(ctrl_key_event('z'));
        assert!(matches!(
            app.copy_requests.as_slice(),
            [CopyRequest::Cancel { id: 1 }]
        ));
    }

    #[test]
    fn a_copy_is_confirmed_in_every_confirm_mode() {
        for mode in [
            CommandConfirmMode::Never,
            CommandConfirmMode::Allowlist,
            CommandConfirmMode::Always,
            CommandConfirmMode::Explain,
        ] {
            let mut app = app_ready_to_copy();
            app.confirm_mode = mode;
            app.handle_key(code_key(crossterm::event::KeyCode::F(5)));
            assert!(
                app.copy_requests.is_empty(),
                "{mode:?}: started without asking"
            );
            assert!(
                matches!(
                    app.file_panels.as_ref().and_then(|fp| fp.dialog.as_ref()),
                    Some(crate::file_panels::PanelDialog::ConfirmCopy(_))
                ),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn the_overwrite_question_takes_keys_on_both_layouts_even_with_panels_closed() {
        use crate::file_panels::CopyRequest;
        use filar_transport::OverwriteDecision as D;
        let mut app = app_ready_to_copy();
        app.handle_key(code_key(crossterm::event::KeyCode::F(5)));
        app.handle_key(code_key(crossterm::event::KeyCode::Enter));
        app.handle_key(code_key(crossterm::event::KeyCode::Esc)); // close panels
        assert!(app.file_panels.is_none());
        app.copy_requests.clear();
        for (c, want) in [
            ('o', D::Overwrite),
            ('ы', D::Skip),
            ('a', D::OverwriteAll),
            ('т', D::SkipAll),
        ] {
            app.ask_copy_overwrite(1, "/dst/a.txt".into());
            press(&mut app, 'x'); // other keys wait for an answer
            assert!(app.copy_requests.is_empty());
            press(&mut app, c);
            assert!(
                matches!(app.copy_requests.pop(), Some(CopyRequest::Answer { id: 1, decision }) if decision == want),
                "{c}"
            );
        }
        // `c` copies in the panels; here it must not cancel the copy.
        app.ask_copy_overwrite(1, "/dst/a.txt".into());
        press(&mut app, 'c');
        assert!(app.copy_requests.is_empty());
        app.handle_key(code_key(crossterm::event::KeyCode::Esc));
        assert!(matches!(
            app.copy_requests.pop(),
            Some(CopyRequest::Answer {
                decision: D::Cancel,
                ..
            })
        ));
        assert!(app.input.is_empty(), "answers never reach the agent input");
    }

    #[test]
    fn a_finished_copy_leaves_ctrl_j_and_the_counter_but_jobs_stay() {
        use filar_agent::background::JobState;
        let mut app = app_ready_to_copy();
        let plan = app
            .file_panels
            .as_ref()
            .and_then(|fp| fp.copy_plan().ok())
            .expect("plan");
        let sid = app.sessions[app.active].id;
        let jobs = |s: SessionId| {
            if s == sid {
                vec![job("job-1", JobState::Done { exit_code: 0 })]
            } else {
                Vec::new()
            }
        };
        for (i, report) in [
            filar_transport::CopyReport {
                copied: 1,
                ..Default::default()
            },
            filar_transport::CopyReport {
                failed: vec![("/src/a.txt".into(), "denied".into())],
                ..Default::default()
            },
            filar_transport::CopyReport {
                cancelled: true,
                ..Default::default()
            },
        ]
        .into_iter()
        .enumerate()
        {
            let id = i as u64 + 1;
            app.start_copy(plan.clone());
            app.refresh_operations_with(jobs);
            // Running: listed next to the finished background job.
            let ids: Vec<_> = app.operations.iter().map(|o| o.id.clone()).collect();
            assert_eq!(ids, vec!["job-1".to_string(), format!("copy-{id}")]);
            assert_eq!(app.operation_counts().running, 1);
            app.finish_copy(id, report);
            app.refresh_operations_with(jobs);
            // Done, failed or cancelled: gone; the job is untouched.
            let ids: Vec<_> = app.operations.iter().map(|o| o.id.as_str()).collect();
            assert_eq!(ids, vec!["job-1"]);
            let c = app.operation_counts();
            assert_eq!((c.running, c.done, c.failed, c.cancelled), (0, 1, 0, 0));
            assert!(app.file_copies.is_empty());
        }
        // Numbers stay unique after copies leave.
        app.start_copy(plan);
        assert_eq!(app.running_copy().map(|c| c.id), Some(4));
    }

    #[test]
    fn a_finished_copy_reports_in_the_chat_and_refreshes_the_target_panel() {
        use crate::file_panels::PanelRequest;
        let mut app = app_ready_to_copy();
        app.handle_key(code_key(crossterm::event::KeyCode::F(5)));
        app.handle_key(code_key(crossterm::event::KeyCode::Enter));
        app.finish_copy(
            1,
            filar_transport::CopyReport {
                copied: 1,
                bytes: 5,
                ..Default::default()
            },
        );
        assert!(app.running_copy().is_none());
        let said = app.messages.iter().any(|m| matches!(m, ChatBlock::System(t) if t.contains("Copy done") && t.contains("web1:/dst")));
        assert!(said, "{:?}", app.messages);
        let fp = app.file_panels.as_ref().expect("panels");
        assert!(fp
            .requests
            .iter()
            .any(|r| matches!(r, PanelRequest::List { path, .. } if path == "/dst")));
        assert!(
            app.operations.iter().all(|op| op.id != "copy-1"),
            "a finished copy leaves Ctrl+J (#545)"
        );
    }

    // ── Log query block (#584) ───────────────────────────────────────

    fn log_query_done(app: &mut App, command: &str) {
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::LogQueryFinished {
                command: command.into(),
                source: "vlogs-prod".into(),
                language: "LogsQL".into(),
                query: "error".into(),
                start: "2026-11-01T10:00:00Z".into(),
                end: "2026-11-01T11:00:00Z".into(),
                lines: 2,
                truncated: true,
                raw: vec![
                    "2026-11-01 10:05:00 connection refused".into(),
                    "2026-11-01 10:06:00 connection refused".into(),
                ],
            },
        });
    }

    #[test]
    fn a_log_query_gets_its_summary_raw_lines_and_f1_count() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        let command = "query_logs vlogs-prod --start 2026-11-01T10:00:00Z --end 2026-11-01T11:00:00Z --limit 200: error";
        propose(&mut app, 901, command, "query_logs");
        assert!(app.safety_scores.get(&901).is_none(), "a log query is never rated");
        log_query_done(&mut app, command);
        finished(&mut app, command);
        let idx = app.messages.len() - 1;
        let detail = app.log_details.get(&idx).expect("detail linked to the block");
        assert_eq!(detail.summary(), "vlogs-prod · LogsQL · 10:00–11:00 UTC · 2 lines · truncated");
        assert_eq!(app.log_queries.get("vlogs-prod"), Some(&1));

        let theme = crate::ui::theme::Theme::default_dark();
        let mut cache = crate::ui::layout_cache::ChatLayoutCache::new();
        cache.log_details = app.log_details.clone();
        let text = |cache: &crate::ui::layout_cache::ChatLayoutCache| {
            cache
                .lines
                .iter()
                .map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Collapsed: the summary, not the raw lines.
        let collapsed: std::collections::HashSet<usize> = [idx].into();
        cache.rebuild(&app.messages, 120, &theme, &collapsed, 1);
        let shown = text(&cache);
        assert!(shown.contains("vlogs-prod · LogsQL · 10:00–11:00 UTC · 2 lines · truncated"), "{shown}");
        assert!(!shown.contains("lines (2 of 2)"), "{shown}");
        // Expanded: the lines behind the fold.
        cache.rebuild(&app.messages, 120, &theme, &std::collections::HashSet::new(), 2);
        let shown = text(&cache);
        assert!(shown.contains("lines (2 of 2):"), "{shown}");
        assert!(shown.contains("2026-11-01 10:06:00 connection refused"), "{shown}");
    }

    #[test]
    fn a_window_across_midnight_shows_its_dates() {
        let detail = LogDetail {
            command: String::new(),
            source: "v".into(),
            language: "LogsQL".into(),
            start: "2026-11-01T23:55:00Z".into(),
            end: "2026-11-02T00:05:00Z".into(),
            lines: 1,
            truncated: false,
            raw: Vec::new(),
        };
        assert_eq!(detail.summary(), "v · LogsQL · 11-01 23:55–11-02 00:05 UTC · 1 line");
    }

    #[test]
    fn details_are_matched_by_command_not_by_order() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        propose(&mut app, 902, "query_logs a", "query_logs");
        log_query_done(&mut app, "query_logs b");
        finished(&mut app, "query_logs a");
        assert!(app.log_details.is_empty(), "another command's detail is not linked");
        assert_eq!(app.pending_log_details.len(), 1, "and it is kept for its own block");
        propose(&mut app, 903, "query_logs b", "query_logs");
        finished(&mut app, "query_logs b");
        assert_eq!(app.log_details.len(), 1);
        assert!(app.pending_log_details.is_empty());
    }

    // ── Safety rating (#551) ─────────────────────────────────────────

    fn propose(app: &mut App, id: u64, command: &str, tool: &str) {
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandProposed {
                proposal_id: id,
                command: command.into(),
                explanation: "why".into(),
                destructive: false,
                tool: filar_core::ToolInvocation {
                    name: tool.into(),
                    arguments: serde_json::json!({ "command": command }),
                },
                confirm_mode: filar_core::CommandConfirmMode::Always,
            },
        });
    }

    fn scored(app: &mut App, id: u64, pct: Option<u8>) {
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandScored {
                proposal_id: id,
                safety_pct: pct,
                confidence: Some(0.9),
                model: "jev".into(),
                cost_usd: Some(0.0001),
                unavailable: pct.is_none(),
            },
        });
    }

    fn finished(app: &mut App, command: &str) {
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::CommandFinished {
                proposal_id: None,
                command: command.into(),
                output: "ok".into(),
                denied: false,
                exit_code: None,
                duration_ms: None,
            },
        });
    }

    #[test]
    fn the_dialog_opens_at_once_and_fills_in_the_rating() {
        use crossterm::event::KeyCode;
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.risk_scorer_on = true;
        propose(&mut app, 501, "rm -rf /tmp/x", "run_command");
        let (tx, mut rx) = oneshot::channel();
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::ConfirmationRequest {
            session_id,
            command: "rm -rf /tmp/x".into(),
            explanation: "why".into(),
            destructive: false,
            respond_to: tx,
        });
        // No waiting on the scorer: the dialog is up, the rating pending.
        assert_eq!(app.mode, AppMode::Confirming);
        assert_eq!(app.confirm_safety(), Some(&SafetyScore::Pending));
        scored(&mut app, 501, Some(35));
        assert!(matches!(
            app.confirm_safety(),
            Some(SafetyScore::Ready { pct: 35, .. })
        ));
        // The rating changes nothing about the decision: still the user's.
        assert_eq!(app.mode, AppMode::Confirming);
        app.handle_key(key_event(KeyCode::Char('a')));
        assert_eq!(rx.try_recv(), Ok(true));
        let idx = app.messages.len() - 1;
        assert_eq!(
            app.safety_badges().get(&idx),
            Some(&("35%".to_string(), SafetyLevel::Danger))
        );
        assert_eq!(app.risk_ratings, 1);
        assert_eq!(app.risk_cost_usd, Some(0.0001));
    }

    #[test]
    fn a_rating_after_the_command_finished_lands_on_its_block() {
        // Auto-approved: the block exists before the rating arrives.
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        propose(&mut app, 502, "ls -la", "run_command");
        finished(&mut app, "ls -la");
        let idx = app.messages.len() - 1;
        assert_eq!(
            app.safety_badges().get(&idx),
            Some(&("rating…".to_string(), SafetyLevel::Muted))
        );
        let rev = app.message_rev;
        scored(&mut app, 502, Some(97));
        assert_ne!(app.message_rev, rev, "the badge is in the cached layout");
        assert_eq!(
            app.safety_badges().get(&idx),
            Some(&("97%".to_string(), SafetyLevel::Safe))
        );
        // Unavailable reads as such.
        propose(&mut app, 503, "uptime", "run_command");
        finished(&mut app, "uptime");
        scored(&mut app, 503, None);
        let idx = app.messages.len() - 1;
        assert_eq!(
            app.safety_badges().get(&idx).map(|b| b.0.as_str()),
            Some("unavailable")
        );
    }

    #[test]
    fn without_a_scorer_nothing_is_shown() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        propose(&mut app, 504, "ls", "run_command");
        finished(&mut app, "ls");
        assert!(app.safety_badges().is_empty());
        assert!(app.safety_scores.is_empty());
    }

    #[test]
    fn job_bookkeeping_is_not_rated() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        propose(
            &mut app,
            505,
            "list_background_jobs",
            filar_agent::tools::TOOL_LIST_BACKGROUND_JOBS,
        );
        assert!(app.safety_scores.is_empty());
    }

    #[test]
    fn a_replaced_history_shows_no_stale_badge() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        propose(&mut app, 506, "ls", "run_command");
        finished(&mut app, "ls");
        scored(&mut app, 506, Some(90));
        let idx = app.messages.len() - 1;
        app.messages[idx] = ChatBlock::Command {
            command: "something else".into(),
            explanation: String::new(),
            output: None,
            approved: true,
            tool: None,
        };
        assert!(app.safety_badges().is_empty());
    }

    #[test]
    fn badges_follow_their_blocks_through_compaction() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        app.messages.clear();
        app.messages.push(ChatBlock::User("old".into()));
        app.messages.push(ChatBlock::Agent("old".into()));
        propose(&mut app, 601, "ls", "run_command");
        finished(&mut app, "ls"); // index 2 — folded away
        app.messages.push(ChatBlock::User("new".into()));
        propose(&mut app, 602, "ls", "run_command");
        finished(&mut app, "ls"); // index 4 — kept
        scored(&mut app, 601, Some(10));
        scored(&mut app, 602, Some(90));
        app.active_session_mut().pending_compaction = Some(3);
        app.apply_compaction(3, "summary".into());
        // [Summary, User(new), Command(ls)] — the kept block is now index 2.
        let badges = app.safety_badges();
        assert_eq!(badges.len(), 1, "{badges:?}");
        assert_eq!(badges.get(&2).map(|b| b.0.as_str()), Some("90%"));
    }

    // ── Safety ratings in the export (#663) ──────────────────────────

    fn export_command(command: &str, approved: bool) -> ChatBlock {
        ChatBlock::Command {
            command: command.into(),
            explanation: String::new(),
            output: None,
            approved,
            tool: None,
        }
    }

    fn ready(pct: u8, confidence: Option<f32>) -> SafetyScore {
        SafetyScore::Ready {
            pct,
            confidence,
            model: "jev".into(),
        }
    }

    fn rated_export(blocks: &[ChatBlock], by_block: Vec<(usize, SafetyScore)>) -> String {
        let safety = ExportSafety {
            by_block: by_block.into_iter().collect(),
            thresholds: (70, 40),
        };
        messages_to_markdown_rated(blocks, "test", &None, &safety)
    }

    #[test]
    fn the_export_writes_each_rating_after_its_command() {
        let blocks = vec![
            export_command("ls", true),
            export_command("chmod 600 key", true),
            export_command("rm -rf /tmp/x", false),
            export_command("uptime", true),
            export_command("df -h", true),
            export_command("free -m", true),
        ];
        let md = rated_export(
            &blocks,
            vec![
                (0, ready(88, Some(0.9))),
                (1, ready(55, Some(0.9))),
                (2, ready(12, Some(0.9))),
                (3, ready(62, Some(0.3))),
                (
                    4,
                    SafetyScore::Unavailable {
                        model: "jev".into(),
                    },
                ),
                (5, SafetyScore::Pending),
            ],
        );
        assert!(md.contains("**$ ls** · safety 88%\n"), "{md}");
        assert!(
            md.contains("**$ chmod 600 key** · safety 55% ⚠ warn\n"),
            "{md}"
        );
        assert!(
            md.contains("**$ rm -rf /tmp/x** · safety 12% ⛔ danger *(denied)*\n"),
            "the rating and the denial stand together: {md}"
        );
        assert!(md.contains("**$ uptime** · safety ~62% ⚠ warn\n"), "{md}");
        assert!(md.contains("**$ df -h** · safety: unavailable\n"), "{md}");
        assert!(
            md.contains("**$ free -m** · safety: not rated yet\n"),
            "{md}"
        );
        assert!(
            md.contains("Safety scorer: jev, warn below 70%, danger below 40%\n"),
            "{md}"
        );
    }

    #[test]
    fn an_unrated_command_reads_as_before() {
        let blocks = vec![
            ChatBlock::User("check".into()),
            export_command("ls", true),
            export_command("rm x", false),
        ];
        let rated = rated_export(&blocks, Vec::new());
        let plain = messages_to_markdown(&blocks, "test", &None);
        // The date line is the clock's, not the export's.
        let body = |md: &str| {
            md.lines()
                .filter(|l| !l.starts_with("Date: "))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(body(&rated), body(&plain));
        assert!(!rated.contains("Safety scorer"), "no ratings, no header");
        assert!(!rated.contains("safety"));
    }

    #[test]
    fn only_pending_ratings_name_no_scorer() {
        let md = rated_export(
            &[export_command("ls", true)],
            vec![(0, SafetyScore::Pending)],
        );
        assert!(!md.contains("Safety scorer"), "{md}");
        assert!(md.contains("· safety: not rated yet"), "{md}");
    }

    #[test]
    fn export_ratings_stay_on_their_commands_through_compaction() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        app.messages.clear();
        app.messages.push(ChatBlock::User("old".into()));
        propose(&mut app, 701, "rm -rf /tmp/old", "run_command");
        finished(&mut app, "rm -rf /tmp/old"); // index 1 — folded away
        app.messages.push(ChatBlock::User("new".into()));
        propose(&mut app, 702, "ls", "run_command");
        finished(&mut app, "ls"); // index 3 — kept
        scored(&mut app, 701, Some(10));
        scored(&mut app, 702, Some(90));
        app.active_session_mut().pending_compaction = Some(2);
        app.apply_compaction(2, "summary".into());
        // A second fold puts the folded links after the first ones.
        app.messages.push(ChatBlock::User("newer".into()));
        propose(&mut app, 703, "uptime", "run_command");
        finished(&mut app, "uptime");
        scored(&mut app, 703, Some(95));
        let ls_idx = app
            .messages
            .iter()
            .position(|b| matches!(b, ChatBlock::Command { command, .. } if command == "ls"))
            .unwrap();
        app.active_session_mut().pending_compaction = Some(ls_idx + 1);
        app.apply_compaction(ls_idx + 1, "summary 2".into());

        let history = app.full_history();
        let safety = app.export_safety();
        assert_eq!(safety.by_block.len(), 3, "{safety:?}");
        let md = messages_to_markdown_rated(&history, "test", &None, &safety);
        assert!(
            md.contains("**$ rm -rf /tmp/old** · safety 10% ⛔ danger"),
            "{md}"
        );
        assert!(md.contains("**$ ls** · safety 90%\n"), "{md}");
        assert!(md.contains("**$ uptime** · safety 95%\n"), "{md}");
        // Every rating sits on the command it was given for, nowhere else.
        for (idx, score) in &safety.by_block {
            let ChatBlock::Command { command, .. } = &history[*idx] else {
                panic!("rating on a non-command block {idx}");
            };
            let expected = match command.as_str() {
                "rm -rf /tmp/old" => 10,
                "ls" => 90,
                "uptime" => 95,
                other => panic!("unexpected {other}"),
            };
            assert!(matches!(score, SafetyScore::Ready { pct, .. } if *pct == expected));
        }
    }

    #[test]
    fn a_stale_link_writes_no_rating_in_the_export() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        propose(&mut app, 711, "ls", "run_command");
        finished(&mut app, "ls");
        scored(&mut app, 711, Some(90));
        let idx = app.messages.len() - 1;
        app.messages[idx] = export_command("something else", true);
        assert!(app.export_safety().by_block.is_empty());
    }

    #[test]
    fn a_restored_session_exports_without_folded_ratings() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        app.messages.clear();
        app.messages.push(ChatBlock::User("old".into()));
        propose(&mut app, 721, "ls", "run_command");
        finished(&mut app, "ls");
        scored(&mut app, 721, Some(90));
        app.messages.push(ChatBlock::User("new".into()));
        app.active_session_mut().pending_compaction = Some(2);
        app.apply_compaction(2, "summary".into());
        assert_eq!(app.folded_block_proposals.len(), 1);
        // The saved file holds the same folded `ls`: only a cleared link
        // keeps the old rating off it.
        let saved = crate::runner::session_snapshot(&app, "test", "1", "t");
        app.apply_loaded_session(saved);
        assert!(!app.active_session().folded_history.is_empty());
        assert!(app.folded_block_proposals.is_empty());
        assert!(app.export_safety().by_block.is_empty());
    }

    #[test]
    fn log_details_follow_their_blocks_through_compaction() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.messages.clear();
        app.messages.push(ChatBlock::User("old".into()));
        app.messages.push(ChatBlock::Agent("old".into()));
        propose(&mut app, 611, "query_logs old", "query_logs");
        log_query_done(&mut app, "query_logs old");
        finished(&mut app, "query_logs old"); // index 2 — folded away
        app.messages.push(ChatBlock::User("new".into()));
        propose(&mut app, 612, "query_logs new", "query_logs");
        log_query_done(&mut app, "query_logs new");
        finished(&mut app, "query_logs new"); // index 4 — kept
        app.active_session_mut().pending_compaction = Some(3);
        app.apply_compaction(3, "summary".into());
        assert_eq!(app.log_details.len(), 1, "the folded block's detail is gone");
        assert_eq!(app.log_details.get(&2).map(|d| d.command.as_str()), Some("query_logs new"));
    }

    #[test]
    fn a_restored_session_starts_without_ratings() {
        let mut app = App::new("local".into(), CommandConfirmMode::Never);
        app.risk_scorer_on = true;
        propose(&mut app, 701, "ls", "run_command");
        finished(&mut app, "ls");
        scored(&mut app, 701, Some(90));
        assert_eq!(app.risk_ratings, 1);
        let saved = crate::runner::session_snapshot(&app, "test", "1", "t");
        app.apply_loaded_session(saved);
        assert!(app.safety_badges().is_empty());
        assert!(app.safety_scores.is_empty());
        assert_eq!(
            app.risk_ratings, 0,
            "F1 does not count the replaced tab's ratings"
        );
        assert_eq!(app.risk_cost_usd, None);
    }

    fn kube_test_target(namespaces: &[&str]) -> filar_core::KubeCluster {
        filar_core::KubeCluster {
            name: "prod-eu".into(),
            context: "prod-context".into(),
            namespaces: namespaces
                .iter()
                .map(|namespace| (*namespace).into())
                .collect(),
            default_namespace: namespaces.get(1).map(|namespace| (*namespace).into()),
            tags: vec!["prod".into()],
            ..Default::default()
        }
    }

    fn kube_test_app(namespaces: &[&str]) -> App {
        let mut app = App::new("local".into(), CommandConfirmMode::Always);
        app.kube_clusters = vec![kube_test_target(namespaces)];
        app
    }

    fn select_test_cluster(app: &mut App) {
        app.open_host_select();
        app.host_select_index = 1;
        app.select_host();
    }

    #[test]
    fn ctrl_o_lists_clusters_and_offers_the_configured_default_namespace() {
        let mut app = kube_test_app(&["default", "shop"]);
        app.open_host_select();
        let rows = app.host_select_rows();
        assert!(rows
            .iter()
            .any(|row| matches!(row, HostSelectRow::KubeHeader { count: 1 })));
        assert!(rows.iter().any(|row| matches!(
            row,
            HostSelectRow::Kube {
                cluster: 0,
                selection: 1
            }
        )));
        select_test_cluster(&mut app);
        assert_eq!(
            app.kube.as_ref().map(|kube| kube.target.name.as_str()),
            Some("prod-eu")
        );
        let select = app
            .kube_namespace_select
            .as_ref()
            .expect("namespace chooser");
        assert_eq!(select.namespaces, ["default", "shop"]);
        assert_eq!(select.index, 1, "default_namespace is preselected");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let requests = app.take_pending_kube_connects();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].namespace.as_deref(), Some("shop"));
        assert!(!requests[0].discover);
        assert_eq!(
            app.kube.as_ref().and_then(|kube| kube.namespace.as_deref()),
            Some("shop")
        );
    }

    #[test]
    fn discovered_namespaces_reuse_the_established_cluster_connection() {
        let mut app = kube_test_app(&[]);
        select_test_cluster(&mut app);
        let request = app.take_pending_kube_connects().remove(0);
        assert!(request.discover);
        assert!(app.complete_kube_connection(
            request.session_id,
            request.connection_id,
            vec!["default".into(), "shop".into()],
        ));
        let select = app
            .kube_namespace_select
            .as_mut()
            .expect("discovered choices");
        assert!(!select.loading);
        select.index = 1;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.kube.as_ref().and_then(|kube| kube.namespace.as_deref()),
            Some("shop")
        );
        assert!(
            app.take_pending_kube_connects().is_empty(),
            "discovery already connected"
        );
    }

    #[test]
    fn cancelling_discovery_rejects_its_late_result() {
        let mut app = kube_test_app(&[]);
        select_test_cluster(&mut app);
        let request = app.take_pending_kube_connects().remove(0);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.kube_connection_is_current(request.session_id, request.connection_id));
        assert!(!app.complete_kube_connection(
            request.session_id,
            request.connection_id,
            vec!["shop".into()],
        ));
        assert!(app.kube_namespace_select.is_none());
    }

    #[test]
    fn cluster_restore_reconnects_by_name_to_the_saved_namespace() {
        let mut app = kube_test_app(&["default", "shop"]);
        app.restore_kube_snapshot(filar_core::KubeSessionSnapshot {
            target: "prod-eu".into(),
            namespace: Some("shop".into()),
            pod: None,
        });
        let requests = app.take_pending_kube_connects();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target.context, "prod-context");
        assert_eq!(requests[0].namespace.as_deref(), Some("shop"));
        assert!(!requests[0].discover);
        assert!(
            app.kube_namespace_select.is_none(),
            "restore does not ask again"
        );
    }

    #[test]
    fn a_connection_failure_leaves_the_cluster_tab_usable() {
        let mut app = kube_test_app(&["shop"]);
        app.restore_kube_snapshot(filar_core::KubeSessionSnapshot {
            target: "prod-eu".into(),
            namespace: Some("shop".into()),
            pod: None,
        });
        let request = app.take_pending_kube_connects().remove(0);
        app.fail_kube_connection(
            request.session_id,
            request.connection_id,
            "access denied".into(),
        );
        assert!(app.kube.is_some());
        assert!(matches!(
            app.messages.last(),
            Some(ChatBlock::Error(error)) if error.contains("access denied")
        ));
    }

    fn connected_kube_app() -> App {
        let mut app = App::new("prod-eu".into(), CommandConfirmMode::Always);
        app.kube = Some(KubeTabState {
            target: kube_test_target(&["shop"]),
            namespace: Some("shop".into()),
            connection_id: 1,
            pod: None,
        });
        app
    }

    #[test]
    fn a_cluster_tab_expects_a_rating_for_typed_requests_and_log_queries() {
        let mut app = connected_kube_app();
        app.risk_scorer_on = true;
        propose(&mut app, 631, "k8s_get pod -n shop --limit 50", "k8s_get");
        assert_eq!(app.safety_scores.get(&631), Some(&SafetyScore::Pending));
        propose(&mut app, 632, "query_logs vlogs-prod: error", "query_logs");
        assert_eq!(app.safety_scores.get(&632), Some(&SafetyScore::Pending));
        propose(&mut app, 633, "pod_logs_history web-1", "pod_logs_history");
        assert_eq!(app.safety_scores.get(&633), Some(&SafetyScore::Pending));
        // The block gets its badge once the rating lands.
        finished(&mut app, "pod_logs_history web-1");
        scored(&mut app, 633, Some(96));
        let idx = app.messages.len() - 1;
        assert_eq!(
            app.safety_badges()
                .get(&idx)
                .map(|(label, _)| label.as_str()),
            Some("96%")
        );

        // A cancelled turn leaves no badge at "rating…".
        propose(
            &mut app,
            635,
            "k8s_describe pod web-1 -n shop",
            "k8s_describe",
        );
        assert_eq!(app.safety_scores.get(&635), Some(&SafetyScore::Pending));
        let session_id = app.sessions[app.active].id;
        app.handle_agent_event(TuiEvent::Agent {
            session_id,
            event: filar_agent::AgentEvent::Cancelled { proposal_id: Some(635) },
        });
        assert_eq!(app.safety_scores.get(&635), None);
        assert!(
            matches!(app.safety_scores.get(&633), Some(SafetyScore::Ready { .. })),
            "ratings that arrived stay"
        );

        // Without `[risk_scorer]` nothing is pending.
        let mut off = connected_kube_app();
        propose(&mut off, 634, "k8s_get pod -n shop --limit 50", "k8s_get");
        assert!(off.safety_scores.is_empty());
    }

    fn assert_shell_refusal(app: &App) {
        assert!(matches!(
            app.messages.last(),
            Some(ChatBlock::System(message)) if message == KUBE_SHELL_REFUSAL
        ));
        assert!(!app.agent_running);
        assert_eq!(app.mode, AppMode::Normal);
    }

    #[test]
    fn cluster_tabs_refuse_terminal_file_panels_and_shell_escape() {
        let mut terminal = connected_kube_app();
        terminal.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_shell_refusal(&terminal);
        assert!(!terminal.toggle_interactive);

        let mut panels = connected_kube_app();
        panels.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert_shell_refusal(&panels);
        assert!(panels.file_panels.is_none());

        let mut shell = connected_kube_app();
        shell.input = "!date".into();
        shell.cursor_pos = shell.input.chars().count();
        shell.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_shell_refusal(&shell);
        assert!(shell.take_input().is_none());
    }
}
