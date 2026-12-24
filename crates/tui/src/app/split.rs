//! Two panes in one tab (#728): the model.
//!
//! The first pane is an ordinary tab; the second is a session of its own
//! that starts as a copy of the tab's *settings* — target, tags, confirmation
//! mode, LLM profile, working directory — with an empty conversation. It is
//! not a tab: it has no number, `Ctrl+Tab` does not stop on it, and it closes
//! with its tab. At most one split is open at a time.
//!
//! [`App::active`] stays the session keys and events go to, so it is the
//! focused pane's session; the confirmation gate and the tag-policy floor
//! (#414) are computed from that session and are the same in both panes.
//!
//! The second pane gets an executor and a connection of its own (#729): a
//! request waits in [`App::pending_split_executors`] for the runner. Until
//! the connection is there the pane is detached and refuses to run anything,
//! so nothing can go to a wrong host.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use filar_core::ChatBlock;

use super::pod_tab::KubePodConnectRequest;
use crate::event::TuiEvent;
use super::{
    App, AppMode, KubeConnectRequest, KubePodTabState, KubeTabState, NetTabState, Session, SessionId,
};

/// How the working area is divided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitOrientation {
    /// One pane above the other (Ctrl+Up / Ctrl+Down, `/split h`).
    Horizontal,
    /// Side by side (Ctrl+Left / Ctrl+Right, `/split v`).
    Vertical,
}

impl SplitOrientation {
    /// The orientation a Ctrl+arrow asks for, `None` for any other key.
    fn from_key(key: &KeyEvent) -> Option<Self> {
        if key.modifiers != KeyModifiers::CONTROL {
            return None;
        }
        match key.code {
            KeyCode::Up | KeyCode::Down => Some(Self::Horizontal),
            KeyCode::Left | KeyCode::Right => Some(Self::Vertical),
            _ => None,
        }
    }

    /// The orientation named in `/split <arg>`: `h`, `v` or the whole word,
    /// on either keyboard layout.
    fn from_arg(arg: &str) -> Option<Self> {
        match crate::slash::fold_name(arg).as_str() {
            "h" | "horizontal" => Some(Self::Horizontal),
            "v" | "vertical" => Some(Self::Vertical),
            _ => None,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Horizontal => "горизонтально (одна над другой)",
            Self::Vertical => "вертикально (рядом)",
        }
    }
}

/// One of the two panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitPane {
    /// The tab the split was opened in.
    First,
    /// The pane the split added.
    Second,
}

/// The open split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitState {
    /// How the panes are placed.
    pub orientation: SplitOrientation,
    /// The tab the split belongs to.
    pub first: SessionId,
    /// The second pane's session.
    pub second: SessionId,
    /// The pane that has, or gets back when its tab is shown, the keys.
    pub focus: SplitPane,
}

/// What a second pane connects to (#729).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneTarget {
    /// The tab's SSH host, with the credentials the tab connected with;
    /// `configured` is its Ctrl+O index for a tab that has no connection.
    Ssh {
        /// Flat Ctrl+O selection index of the configured target, if any.
        configured: Option<usize>,
    },
    /// A WinRM host, network device or database, by Ctrl+O selection index.
    Selection(usize),
    /// A cluster or a pod: connected through the Kubernetes queues.
    Kube,
}

/// A second pane waiting for an executor from the runner (#729).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRequest {
    /// The pane's session.
    pub pane: SessionId,
    /// The tab it was split from.
    pub source: SessionId,
    /// The target's name, for the label once connected.
    pub label: String,
    /// The tab's working directory.
    pub cwd: Option<String>,
    /// Where to connect.
    pub target: PaneTarget,
}

impl Session {
    /// A session with this one's settings and an empty conversation (#728).
    ///
    /// Connection state is not copied: a cluster pane gets `kube_id` as its
    /// own connection id, a pod pane starts pending, and a network device
    /// starts unprivileged — `!enable` was given to the other connection.
    fn duplicate_settings(&self, kube_id: u64) -> Session {
        let mut copy = Session::new(self.target_name.clone(), self.confirm_mode);
        copy.messages = vec![ChatBlock::System(format!(
            "Вторая панель: настройки как у «{}», разговор свой.",
            self.target_name
        ))];
        copy.prev_confirm_mode = self.prev_confirm_mode;
        copy.llm_profile = self.llm_profile.clone();
        // A pod's shell starts where its image says, as in the tab itself.
        copy.cwd = self.cwd.clone().filter(|_| self.kube.is_none());
        copy.ssh_info = self.ssh_info.clone();
        copy.kube = self.kube.as_ref().map(|kube| KubeTabState {
            target: kube.target.clone(),
            namespace: kube.namespace.clone(),
            connection_id: kube_id,
            pod: kube.pod.as_ref().map(|pod| KubePodTabState {
                debug_target: pod.debug_target.clone(),
                ..KubePodTabState::pending(pod.pod_ref.clone())
            }),
        });
        copy.winrm = self.winrm.clone();
        copy.net = self.net.as_ref().map(|net| NetTabState {
            privileged: false,
            ..net.clone()
        });
        copy.db = self.db.clone();
        copy
    }
}

impl App {
    /// The split of the tab on screen, if it has one.
    pub fn active_split(&self) -> Option<&SplitState> {
        let sid = self.sessions[self.active].id;
        self.split
            .as_ref()
            .filter(|s| s.first == sid || s.second == sid)
    }

    /// Whether `sid` is the second pane — a session that is not a tab.
    pub fn is_split_pane(&self, sid: SessionId) -> bool {
        self.split.as_ref().is_some_and(|s| s.second == sid)
    }

    /// Whether there is anything to list in the tab bar besides one tab.
    pub fn tab_bar_visible(&self) -> bool {
        self.sessions.len() - usize::from(self.split.is_some()) > 1
    }

    /// Index of the tab on screen: the active session, or the tab it is the
    /// second pane of.
    pub fn active_tab_index(&self) -> usize {
        self.active_split()
            .and_then(|s| self.find_session_idx(s.first))
            .unwrap_or(self.active)
    }

    /// The session to activate to show tab `idx`: the pane of it that had
    /// the focus.
    pub(super) fn focused_session_of_tab(&self, idx: usize) -> usize {
        self.split
            .as_ref()
            .filter(|s| s.focus == SplitPane::Second && s.first == self.sessions[idx].id)
            .and_then(|s| self.find_session_idx(s.second))
            .unwrap_or(idx)
    }

    /// Follow `active` when something other than a focus key moved it to a
    /// pane — a confirmation request brings its own session up (#345).
    pub(super) fn sync_split_focus(&mut self) {
        let sid = self.sessions[self.active].id;
        if let Some(split) = self.split.as_mut() {
            if split.first == sid {
                split.focus = SplitPane::First;
            } else if split.second == sid {
                split.focus = SplitPane::Second;
            }
        }
    }

    /// Give the keys to `pane` of the tab on screen. No split — no change.
    pub fn focus_split_pane(&mut self, pane: SplitPane) {
        let Some(split) = self.active_split().copied() else {
            return;
        };
        let sid = match pane {
            SplitPane::First => split.first,
            SplitPane::Second => split.second,
        };
        let Some(idx) = self.find_session_idx(sid) else {
            return;
        };
        self.active = idx;
        self.sessions[idx].has_new = false;
        self.sync_split_focus();
        self.sync_confirm_mode();
    }

    /// Alt+arrow in a split tab, in every mode: left or up is the first
    /// pane, right or down the second. Without two panes on screen the key
    /// goes where it always did — an open terminal included.
    ///
    /// Terminals on macOS often send Option+Left/Right as `Alt+b` / `Alt+f`:
    /// taken too, except in an open terminal, where they are the shell's.
    /// A window that belongs to the app keeps the focus in its pane.
    pub(super) fn handle_pane_focus_key(&mut self, key: &KeyEvent) -> bool {
        if key.modifiers != KeyModifiers::ALT || !self.both_panes_visible(self.active) {
            return false;
        }
        let word_keys = self.mode != AppMode::Interactive;
        let pane = match key.code {
            KeyCode::Left | KeyCode::Up => SplitPane::First,
            KeyCode::Right | KeyCode::Down => SplitPane::Second,
            KeyCode::Char('b') if word_keys => SplitPane::First,
            KeyCode::Char('f') if word_keys => SplitPane::Second,
            _ => return false,
        };
        if !self.app_window_open() {
            self.focus_split_pane(pane);
        }
        true
    }

    /// Ctrl+arrow and `/split h|v`: open a split, turn an open one to the
    /// other orientation, or close it when it already has this one.
    pub fn toggle_split(&mut self, orientation: SplitOrientation) {
        match self.active_split().map(|s| s.orientation) {
            Some(current) if current == orientation => self.close_split(),
            Some(_) if self.refuse_small_terminal(orientation, self.tab_bar_visible()) => {}
            Some(_) => {
                if let Some(split) = self.split.as_mut() {
                    split.orientation = orientation;
                }
            }
            None => self.open_split(orientation),
        }
    }

    /// Open the second pane as a copy of the active tab's settings, or say
    /// why not. The focus stays on the first pane.
    fn open_split(&mut self, orientation: SplitOrientation) {
        if let Some(refusal) = self.split_refusal() {
            self.push_message(ChatBlock::System(refusal));
            self.scroll = 0;
            return;
        }
        if self.refuse_small_terminal(orientation, self.tab_bar_visible()) {
            return;
        }
        let kube_id = if self.kube.is_some() {
            self.next_kube_id()
        } else {
            0
        };
        let first = self.sessions[self.active].id;
        let pane = self.sessions[self.active].duplicate_settings(kube_id);
        let second = pane.id;
        // Pushed last, so no index in use moves.
        self.sessions.push(pane);
        self.request_pane_executor(first, second);
        self.split = Some(SplitState {
            orientation,
            first,
            second,
            focus: SplitPane::First,
        });
        self.push_message(ChatBlock::System(format!(
            "Вкладка разделена {}. Alt+стрелка — в другую панель, та же команда закрывает вторую.",
            orientation.describe()
        )));
        self.scroll = 0;
    }

    /// Queue the executor of the new pane `pane`, a copy of tab `source`.
    ///
    /// Until it is there the pane is marked as connecting and detached:
    /// nothing runs in it and no local terminal opens under a remote name.
    fn request_pane_executor(&mut self, source: SessionId, pane: SessionId) {
        let Some(idx) = self.find_session_idx(pane) else {
            return;
        };
        let session = &self.sessions[idx];
        let target = if let Some(kube) = &session.kube {
            if let Some(pod) = &kube.pod {
                self.pending_kube_pod_connects.push(KubePodConnectRequest {
                    session_id: pane,
                    connection_id: kube.connection_id,
                    cluster: kube.target.clone(),
                    pod_ref: pod.pod_ref.clone(),
                });
            } else {
                self.pending_kube_connects.push(KubeConnectRequest {
                    session_id: pane,
                    target: kube.target.clone(),
                    namespace: kube.namespace.clone(),
                    connection_id: kube.connection_id,
                    discover: false,
                });
            }
            Some(PaneTarget::Kube)
        } else if let Some(winrm) = &session.winrm {
            let at = self.winrm_targets.iter().position(|t| t.name == winrm.target.name);
            at.map(|i| PaneTarget::Selection(self.winrm_selection_base() + i))
        } else if let Some(net) = &session.net {
            let at = self.net_targets.iter().position(|t| t.name == net.target.name);
            at.map(|i| PaneTarget::Selection(self.net_selection_base() + i))
        } else if let Some(db) = &session.db {
            let at = self.db_targets.iter().position(|t| t.name == db.target.name);
            at.map(|i| PaneTarget::Selection(self.db_selection_base() + i))
        } else if let Some(info) = &session.ssh_info {
            let at = self
                .ssh_targets
                .iter()
                .position(|t| format!("{}@{}:{}", t.user, t.host, t.port) == *info);
            Some(PaneTarget::Ssh {
                configured: at.map(|i| i + 1), // 0 is the local machine
            })
        } else {
            self.pending_local_executors.push(pane);
            return;
        };
        // A target gone from the config cannot be connected a second time.
        let target = target.unwrap_or(PaneTarget::Ssh { configured: None });
        let label = session.target_name.clone();
        self.pending_split_executors.push(PaneRequest {
            pane,
            source,
            label: label.clone(),
            cwd: session.cwd.clone(),
            target: target.clone(),
        });
        let session = &mut self.sessions[idx];
        session.executor_detached = true;
        if target != PaneTarget::Kube {
            session.target_name = format!("~{label}");
            session.connecting = Some(label);
            self.split_connecting = Some(pane);
        }
    }

    /// A connection attempt of `sid` is over (the runner's
    /// `TransportChanged` / `TransportSwapFailed`). The pending floor of a
    /// Ctrl+O switch in another tab is not this pane's to release (#414).
    pub fn settle_connect(&mut self, sid: SessionId, swapped: bool) {
        if self.split_connecting == Some(sid) {
            self.split_connecting = None;
            self.split_connected = Some(sid);
            self.sync_confirm_mode();
        } else {
            self.settle_pending_swap();
        }
        self.connect_settled(sid, swapped);
    }

    /// An event of a second pane's first connection, as the runner receives
    /// it: `None` when the pane was closed or has picked another target
    /// since. The task may have queued it before it was stopped, and it must
    /// change neither that choice nor a switch pending in another tab.
    ///
    /// A missing password is never asked for here: the one password entry
    /// may be waiting for another host, and the answer would go to this one.
    /// The pane says what to do instead.
    pub(crate) fn admit_pane_event(&mut self, event: TuiEvent) -> Option<TuiEvent> {
        let sid = event.session_id()?;
        let connecting = self.split_connecting == Some(sid);
        match event {
            TuiEvent::PasswordNeeded { target, .. } if connecting => {
                let idx = self.find_session_idx(sid)?;
                self.sessions[idx].messages.push(ChatBlock::Error(format!(
                    "Панель не подключена: пароль для {} не сохранён. Подключите её через Ctrl+O — \
                     там его можно ввести.",
                    target.name
                )));
                self.sessions[idx].message_rev += 1;
                Some(TuiEvent::TransportSwapFailed { session_id: sid })
            }
            TuiEvent::PasswordNeeded { .. }
            | TuiEvent::TransportChanged { .. }
            | TuiEvent::TransportSwapFailed { .. } => connecting.then_some(event),
            _ => (connecting || self.split_connected == Some(sid)).then_some(event),
        }
    }

    /// The two panes on screen, if the tab is split and both fit.
    pub(crate) fn visible_panes(&self) -> Option<[SessionId; 2]> {
        self.both_panes_visible(self.active)
            .then(|| self.active_split().map(|s| [s.first, s.second]))
            .flatten()
    }

    /// Take the panes whose first connection was superseded.
    pub fn take_abandoned_panes(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.abandoned_panes)
    }

    /// A pane whose connection failed still names its host: Ctrl+T would
    /// open a terminal on this machine under that name.
    pub(super) fn refuse_detached_terminal(&mut self) -> bool {
        if !self.executor_detached || self.ssh_info.is_none() {
            return false;
        }
        self.push_message(ChatBlock::System(
            "Панель не подключена: терминал не открыт. Выберите цель — Ctrl+O.".into(),
        ));
        self.scroll = 0;
        true
    }

    /// Both the active session and `other` are panes on screen now.
    pub(super) fn both_panes_visible(&self, other: usize) -> bool {
        use crate::ui::split::{layout_of, SplitLayout};
        let Some(split) = self.active_split() else {
            return false;
        };
        let sid = self.sessions[other].id;
        (split.first == sid || split.second == sid)
            && matches!(
                layout_of(self, split, self.frame_area),
                SplitLayout::Panes { .. }
            )
    }

    /// Id of the tab on screen: the same for both of its panes.
    pub fn shown_tab_id(&self) -> SessionId {
        self.sessions[self.active_tab_index()].id
    }

    /// Index of the pane beside the active one, if the tab is split.
    pub(crate) fn other_pane_index(&self) -> Option<usize> {
        let split = self.active_split()?;
        self.find_session_idx(match split.focus {
            SplitPane::First => split.second,
            SplitPane::Second => split.first,
        })
    }

    /// An agent works in a session on screen: its spinner needs frames.
    pub fn thinking_on_screen(&self) -> bool {
        self.mode == AppMode::Thinking
            || self
                .other_pane_index()
                .is_some_and(|i| self.sessions[i].mode == AppMode::Thinking)
    }

    /// One animation step for every spinner on screen.
    pub fn advance_spinners(&mut self) {
        if self.mode == AppMode::Thinking || self.runbook_bar_animating() {
            self.tick = self.tick.wrapping_add(1);
        }
        if let Some(i) = self.other_pane_index() {
            let pane = &mut self.sessions[i];
            if pane.mode == AppMode::Thinking {
                pane.tick = pane.tick.wrapping_add(1);
            }
        }
    }

    /// Why the active tab cannot be split now.
    fn split_refusal(&self) -> Option<String> {
        if self.in_fleet() {
            return Some("Во флоте панелей нет: разделите обычную вкладку.".into());
        }
        if let Some(split) = &self.split {
            let name = self
                .find_session_idx(split.first)
                .map_or("", |i| self.sessions[i].target_name.as_str());
            return Some(format!(
                "Уже разделена вкладка «{name}»: одновременно открыты не больше двух панелей."
            ));
        }
        // Mid-connect the label is the new host's while the executor is still
        // the old one's (#433): there is no settled target to copy.
        // A restored tab connects without `connecting`; its floor is pending
        // until the attempt settles, and `!ssh` runs in its own task.
        let ssh_in_flight = self
            .pending_ssh_handle
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        if self.connecting.is_some()
            || self.pending_ssh.is_some()
            || self.ctrl_o_pending_tags.is_some()
            || ssh_in_flight
        {
            return Some("Вкладка ещё подключается: разделите её после подключения.".into());
        }
        None
    }

    /// Say that two panes do not fit the terminal, if they do not (#730).
    fn refuse_small_terminal(&mut self, orientation: SplitOrientation, tab_bar: bool) -> bool {
        use crate::ui::split::{min_split_size, split_fits};
        // Before the first frame the size is unknown; the renderer checks it.
        if self.frame_area.is_empty() || split_fits(orientation, tab_bar, self.frame_area) {
            return false;
        }
        let (w, h) = min_split_size(orientation, tab_bar);
        self.push_message(ChatBlock::System(format!(
            "Терминал мал для двух панелей: нужно {w}×{h}, сейчас {}×{}.",
            self.frame_area.width, self.frame_area.height
        )));
        self.scroll = 0;
        true
    }

    /// A window that belongs to the app, not to a session, is open: it is
    /// drawn in the focused pane and keeps the focus there.
    fn app_window_open(&self) -> bool {
        self.help_overlay_visible
            || self.host_select_visible
            || self.session_select_visible
            || self.path_picker_visible
            || self.save_overlay_visible
            || self.audit_view.is_some()
            || self.file_panels.is_some()
            || self.replay_preview.is_some()
            || self.kube_namespace_select.is_some()
            || self.kube_pod_select.is_some()
            || self.debug_proposal.is_some()
            || self.file_copies.iter().any(|c| c.asking.is_some())
    }

    /// A mouse event over the pane without the focus (#730): a click moves
    /// the focus there and goes on as usual, the wheel scrolls that pane
    /// where it is. Returns `true` when the event is used up.
    pub(super) fn route_mouse_to_pane(&mut self, m: &MouseEvent) -> bool {
        let Some(split) = self.active_split().copied() else {
            return false;
        };
        // A drag stays with the pane it began in.
        if self.mouse_drag.is_some() {
            return false;
        }
        let pane = crate::ui::split::pane_at(self, m.column, m.row);
        let Some(pane) = pane.filter(|pane| *pane != split.focus) else {
            return false;
        };
        if self.app_window_open() {
            return true;
        }
        match m.kind {
            MouseEventKind::Down(_) => {
                self.focus_split_pane(pane);
                false
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.focus_split_pane(pane);
                self.handle_mouse(*m);
                self.focus_split_pane(split.focus);
                true
            }
            _ => {
                self.hovered_button = None;
                true
            }
        }
    }

    /// Close the second pane wherever it is, cancelling its agent; its tab
    /// takes the whole area again.
    pub fn close_split(&mut self) {
        let Some(split) = self.split else {
            return;
        };
        let back_to = match self.sessions[self.active].id {
            sid if sid == split.second => split.first,
            sid => sid,
        };
        if let Some(idx) = self.find_session_idx(split.second) {
            // The transcript is written for the active session.
            self.active = idx;
            self.save_transcript_silent();
            if let Some(token) = &self.sessions[idx].cancellation {
                token.cancel();
            }
            // An unanswered command is denied, not left waiting.
            if let Some(mut confirm) = self.sessions[idx].pending_confirm.take() {
                confirm.reply(false);
            }
            self.forget_connection_requests(split.second);
            self.sessions.remove(idx);
            self.closed_ids.push(split.second);
        }
        self.replay_runs.remove(&split.second);
        self.pending_split_executors.retain(|r| r.pane != split.second);
        self.pending_local_executors.retain(|id| *id != split.second);
        self.pending_kube_connects.retain(|r| r.session_id != split.second);
        self.pending_kube_pod_connects.retain(|r| r.session_id != split.second);
        for slot in [&mut self.split_connecting, &mut self.split_connected] {
            if *slot == Some(split.second) {
                *slot = None;
            }
        }
        self.split = None;
        self.active = self.find_session_idx(back_to).unwrap_or(0);
        self.sync_confirm_mode();
    }

    /// Take the second panes waiting for an executor (for the runner, #729).
    pub fn take_pending_split_executors(&mut self) -> Vec<PaneRequest> {
        std::mem::take(&mut self.pending_split_executors)
    }

    /// Ctrl+arrows in the agent view. An open terminal gets them (word
    /// jumps in the shell), and so do windows with their own arrows.
    pub(super) fn handle_split_key(&mut self, key: &KeyEvent) -> bool {
        if !matches!(self.mode, AppMode::Normal | AppMode::Thinking) {
            return false;
        }
        let Some(orientation) = SplitOrientation::from_key(key) else {
            return false;
        };
        self.toggle_split(orientation);
        true
    }

    /// `/split [h|v]`: without an argument it closes an open split, else
    /// opens one side by side.
    pub(super) fn slash_split(&mut self, arg: &str) {
        if arg.is_empty() {
            if self.active_split().is_some() {
                self.close_split();
            } else {
                self.toggle_split(SplitOrientation::Vertical);
            }
            return;
        }
        match SplitOrientation::from_arg(arg) {
            Some(orientation) => self.toggle_split(orientation),
            None => self.push_message(ChatBlock::System(format!(
                "Нет варианта «{arg}». /split v — рядом, /split h — одна над другой, \
                 /split — открыть рядом или закрыть."
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filar_core::CommandConfirmMode;
    use tokio_util::sync::CancellationToken;

    fn app() -> App {
        App::new("local".into(), CommandConfirmMode::Allowlist)
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn second(app: &App) -> &Session {
        let sid = app.split.expect("split open").second;
        &app.sessions[app.find_session_idx(sid).expect("pane session")]
    }

    fn slash(app: &mut App, line: &str) {
        for c in line.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    fn prod_target() -> filar_core::SshTarget {
        filar_core::SshTarget {
            name: "db1".into(),
            host: "db1.example".into(),
            port: 22,
            user: "ops".into(),
            auth: filar_core::SshAuth::Key {
                path: None,
                passphrase: None,
            },
            host_key_policy: filar_core::HostKeyPolicy::Tofu,
            tags: vec!["prod".into()],
        }
    }

    #[test]
    fn ctrl_arrows_open_and_close_by_orientation() {
        for (open, close, orientation) in [
            (KeyCode::Up, KeyCode::Up, SplitOrientation::Horizontal),
            (KeyCode::Down, KeyCode::Up, SplitOrientation::Horizontal),
            (KeyCode::Left, KeyCode::Left, SplitOrientation::Vertical),
            (KeyCode::Right, KeyCode::Left, SplitOrientation::Vertical),
        ] {
            let mut app = app();
            app.handle_key(ctrl(open));
            let split = app.split.expect("opened");
            assert_eq!(split.orientation, orientation);
            assert_eq!(split.focus, SplitPane::First);
            assert_eq!(app.sessions.len(), 2);
            assert_eq!(app.active, 0, "focus stays");
            app.handle_key(ctrl(close));
            assert!(app.split.is_none());
            assert_eq!(app.sessions.len(), 1);
            assert_eq!(app.take_closed_ids(), vec![split.second]);
        }
    }

    #[test]
    fn the_other_orientation_turns_the_split_and_keeps_the_pane() {
        let mut app = app();
        app.handle_key(ctrl(KeyCode::Right));
        let before = app.split.unwrap();
        app.handle_key(ctrl(KeyCode::Down));
        let after = app.split.unwrap();
        assert_eq!(after.orientation, SplitOrientation::Horizontal);
        assert_eq!(after.second, before.second);
        assert_eq!(app.sessions.len(), 2);
    }

    #[test]
    fn plain_arrows_and_other_chords_do_not_split() {
        let mut app = app();
        for modifiers in [
            KeyModifiers::NONE,
            KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyModifiers::ALT,
        ] {
            app.handle_key(KeyEvent::new(KeyCode::Left, modifiers));
            assert!(app.split.is_none(), "{modifiers:?}");
        }
    }

    #[test]
    fn the_terminal_and_the_confirmation_window_keep_ctrl_arrows() {
        let mut app = app();
        app.mode = AppMode::Interactive;
        app.handle_key(ctrl(KeyCode::Left));
        assert!(app.split.is_none());
        assert_eq!(app.take_term_input(), Some(b"\x1b[1;5D".to_vec()));

        for mode in [AppMode::Confirming, AppMode::PasswordInput] {
            app.mode = mode;
            app.handle_key(ctrl(KeyCode::Left));
            assert!(app.split.is_none());
        }
    }

    #[test]
    fn the_second_pane_copies_settings_and_not_the_conversation() {
        let mut app = app();
        app.target_name = "db1".into();
        app.ssh_info = Some("ops@db1.example:22".into());
        app.cwd = Some("/srv".into());
        app.llm_profile = Some("fast".into());
        app.confirm_mode = CommandConfirmMode::Always;
        app.sessions[0].confirm_mode = CommandConfirmMode::Always;
        app.sessions[0].prev_confirm_mode = CommandConfirmMode::Never;
        app.input = "черновик".into();
        app.push_message(ChatBlock::System("старое".into()));
        app.sessions[0].tokens_in = 42;

        app.toggle_split(SplitOrientation::Vertical);
        let pane = second(&app);
        assert_eq!(pane.connecting.as_deref(), Some("db1"), "its own connection");
        assert_eq!(pane.ssh_info.as_deref(), Some("ops@db1.example:22"));
        assert_eq!(pane.cwd.as_deref(), Some("/srv"));
        assert_eq!(pane.llm_profile.as_deref(), Some("fast"));
        assert_eq!(pane.confirm_mode, CommandConfirmMode::Always);
        assert_eq!(pane.prev_confirm_mode, CommandConfirmMode::Never);
        assert_eq!(pane.messages.len(), 1, "its own intro only");
        assert!(pane.input.is_empty());
        assert_eq!(pane.tokens_in, 0);
        assert!(pane.mode == AppMode::Normal);
    }

    #[test]
    fn a_cluster_pane_gets_its_own_connection() {
        let mut app = app();
        let kube_id = app.next_kube_id();
        app.kube = Some(KubeTabState {
            target: filar_core::KubeCluster {
                name: "k1".into(),
                tags: vec!["prod".into()],
                ..Default::default()
            },
            namespace: Some("web".into()),
            connection_id: kube_id,
            pod: None,
        });
        app.toggle_split(SplitOrientation::Vertical);
        let kube = second(&app).kube.as_ref().expect("cluster copied");
        assert_eq!(kube.namespace.as_deref(), Some("web"));
        assert_eq!(kube.target.tags, vec!["prod".to_string()]);
        assert_ne!(kube.connection_id, kube_id);
    }

    #[test]
    fn both_panes_have_the_same_tag_policy_floor() {
        let mut app = App::new("db1".into(), CommandConfirmMode::Never);
        app.ssh_targets = vec![prod_target()];
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: CommandConfirmMode::Always,
        }];
        app.ssh_info = Some("ops@db1.example:22".into());
        app.sync_confirm_mode();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);

        app.toggle_split(SplitOrientation::Vertical);
        app.focus_split_pane(SplitPane::Second);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);
        assert_eq!(app.active_ssh_tags(), vec!["prod".to_string()]);
        app.close_split();
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always);
    }

    #[test]
    fn at_most_one_split_and_it_belongs_to_its_tab() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        let split = app.split;
        app.new_tab();
        assert_eq!(app.tab_indices().len(), 2, "a pane is not a tab");
        assert!(app.active_split().is_none());
        app.handle_key(ctrl(KeyCode::Right));
        assert_eq!(app.split, split, "refused, the other split untouched");
        assert_eq!(app.sessions.len(), 3);
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(m)) if m.contains("двух панелей")));
    }

    #[test]
    fn tabs_skip_the_pane_and_come_back_to_the_focused_one() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        let split = app.split.unwrap();
        app.new_tab();
        let other = app.sessions[app.active].id;
        app.switch_to_tab(1);
        app.focus_split_pane(SplitPane::Second);
        assert_eq!(app.sessions[app.active].id, split.second);
        assert_eq!(app.active_tab_index(), 0);

        app.next_tab();
        assert_eq!(app.sessions[app.active].id, other);
        app.prev_tab();
        assert_eq!(app.sessions[app.active].id, split.second);
        app.switch_to_tab(2);
        assert_eq!(app.sessions[app.active].id, other);
        app.switch_to_tab(1);
        assert_eq!(app.sessions[app.active].id, split.second);
        app.focus_split_pane(SplitPane::First);
        assert_eq!(app.sessions[app.active].id, split.first);
    }

    #[test]
    fn closing_the_focused_second_pane_returns_to_the_first() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        let split = app.split.unwrap();
        app.focus_split_pane(SplitPane::Second);
        let token = CancellationToken::new();
        app.cancellation = Some(token.clone());
        app.close_tab();
        assert!(!app.should_quit, "the last tab is still there");
        assert!(token.is_cancelled(), "the pane's agent is stopped");
        assert!(app.split.is_none());
        assert_eq!(app.sessions[app.active].id, split.first);
    }

    #[test]
    fn closing_the_tab_closes_its_second_pane() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        let split = app.split.unwrap();
        app.new_tab();
        app.switch_to_tab(1);
        app.close_tab();
        assert!(app.split.is_none());
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.take_closed_ids(), vec![split.second, split.first]);
    }

    /// An SSH tab on the configured target `db1`, split.
    fn ssh_split() -> (App, SplitState) {
        let mut app = App::new("db1".into(), CommandConfirmMode::Always);
        app.ssh_targets = vec![prod_target()];
        app.ssh_info = Some("ops@db1.example:22".into());
        app.cwd = Some("/srv".into());
        app.toggle_split(SplitOrientation::Vertical);
        let split = app.split.unwrap();
        (app, split)
    }

    #[test]
    fn a_local_pane_gets_a_local_executor_and_a_remote_one_its_own_connection() {
        let mut local = app();
        local.toggle_split(SplitOrientation::Vertical);
        assert_eq!(local.take_pending_local_executors(), vec![local.split.unwrap().second]);
        assert!(local.take_pending_split_executors().is_empty());

        let (mut app, split) = ssh_split();
        assert!(app.take_pending_local_executors().is_empty(), "never this machine");
        assert_eq!(
            app.take_pending_split_executors(),
            vec![PaneRequest {
                pane: split.second,
                source: split.first,
                label: "db1".into(),
                cwd: Some("/srv".into()),
                target: PaneTarget::Ssh { configured: Some(1) },
            }]
        );
        assert!(second(&app).executor_detached);
    }

    #[test]
    fn a_closed_pane_leaves_no_request_behind() {
        let (mut app, _) = ssh_split();
        app.close_split();
        assert!(app.take_pending_split_executors().is_empty());
        app.ssh_info = None;
        app.toggle_split(SplitOrientation::Vertical);
        app.close_split();
        assert!(app.take_pending_local_executors().is_empty());
    }

    #[test]
    fn nothing_runs_in_a_pane_before_it_is_connected() {
        let (mut app, split) = ssh_split();
        app.focus_split_pane(SplitPane::Second);
        app.input = "!id".into();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.take_input().is_none());
        assert_eq!(app.input, "!id", "kept");
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(!app.take_toggle_interactive());

        // The connection failed: the host's name stays, a local terminal
        // must not open under it.
        app.settle_connect(split.second, false);
        assert_eq!(app.target_name, "db1");
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(!app.take_toggle_interactive());
    }

    #[test]
    fn a_pane_connect_and_a_ctrl_o_elsewhere_do_not_touch_each_other() {
        let (mut app, split) = ssh_split();
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: CommandConfirmMode::Always,
        }];
        app.new_tab();
        app.sessions[app.active].confirm_mode = CommandConfirmMode::Never;
        // Ctrl+O to the prod host in the other tab.
        app.host_select_visible = true;
        app.host_select_index = 1;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.ctrl_o_needs_connect);
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always, "pending floor");
        assert!(second(&app).connecting.is_some(), "the pane still connects");
        assert!(app.take_abandoned_panes().is_empty());

        app.settle_connect(split.second, true);
        assert!(second(&app).connecting.is_none());
        assert_eq!(app.confirm_mode, CommandConfirmMode::Always, "the floor stays");
        assert!(app.connecting.is_some());
    }

    fn changed(sid: SessionId) -> TuiEvent {
        TuiEvent::TransportChanged {
            session_id: sid,
            is_local: false,
            ssh_info: Some("ops@db1.example:22".into()),
            alias: Some("db1".into()),
            winrm: None,
            net: None,
            db: None,
        }
    }

    #[test]
    fn a_pane_never_takes_over_a_password_entry() {
        let (mut app, split) = ssh_split();
        // Another host already waits for its password.
        app.new_tab();
        let waiting = app.sessions[app.active].id;
        let mut other = prod_target();
        other.name = "other".into();
        app.handle_agent_event(TuiEvent::PasswordNeeded { session_id: waiting, target: other });
        assert!(app.mode == AppMode::PasswordInput);

        let event = app
            .admit_pane_event(TuiEvent::PasswordNeeded {
                session_id: split.second,
                target: prod_target(),
            })
            .expect("reported as a failure");
        assert!(matches!(event, TuiEvent::TransportSwapFailed { session_id } if session_id == split.second));
        assert_eq!(app.ctrl_o_pending_target.as_ref().unwrap().name, "other");
        assert_eq!(app.ctrl_o_pending_session_id, Some(waiting));
        assert!(matches!(second(&app).messages.last(), Some(ChatBlock::Error(m)) if m.contains("Ctrl+O")));
    }

    #[test]
    fn late_events_of_a_superseded_or_closed_pane_are_dropped() {
        // Closed: a switch pending in another tab keeps its floor.
        let (mut app, split) = ssh_split();
        app.close_split();
        app.ctrl_o_pending_tags = Some(vec!["prod".into()]);
        assert!(app.admit_pane_event(changed(split.second)).is_none());
        assert!(app.ctrl_o_pending_tags.is_some());

        // Superseded by Ctrl+O in the pane.
        let (mut app, split) = ssh_split();
        app.focus_split_pane(SplitPane::Second);
        app.host_select_visible = true;
        app.host_select_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.admit_pane_event(changed(split.second)).is_none());
        assert!(app.connecting.is_some(), "the new choice stands");
    }

    #[test]
    fn a_connected_pane_still_reports_until_it_moves_on() {
        let (mut app, split) = ssh_split();
        let notice = || TuiEvent::Notice { session_id: split.second, text: "ok".into() };
        assert!(app.admit_pane_event(changed(split.second)).is_some());
        app.settle_connect(split.second, true);
        assert!(app.admit_pane_event(notice()).is_some());
        assert!(app.admit_pane_event(changed(split.second)).is_none(), "once");
        app.focus_split_pane(SplitPane::Second);
        app.host_select_visible = true;
        app.host_select_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.admit_pane_event(notice()).is_none());
    }

    #[test]
    fn ctrl_o_in_the_pane_supersedes_its_first_connect() {
        let (mut app, split) = ssh_split();
        app.focus_split_pane(SplitPane::Second);
        app.host_select_visible = true;
        app.host_select_index = 0;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.take_abandoned_panes(), vec![split.second]);
        assert_eq!(app.target_name, "~local");
    }

    #[test]
    fn a_pod_pane_queues_its_own_shell() {
        let mut app = app();
        app.start_pod_connection(
            filar_core::KubeCluster { name: "k1".into(), ..Default::default() },
            "web".into(),
            filar_core::PodRef {
                cluster: "k1".into(),
                namespace: "web".into(),
                pod: filar_core::PodSelector::Name("api-0".into()),
                container: None,
            },
        );
        let tab = app.take_pending_kube_pod_connects().remove(0);
        app.toggle_split(SplitOrientation::Vertical);
        let pane = app.take_pending_kube_pod_connects().remove(0);
        assert_eq!(pane.session_id, app.split.unwrap().second);
        assert_eq!(pane.pod_ref, tab.pod_ref);
        assert_ne!(pane.connection_id, tab.connection_id);
        assert_eq!(app.take_pending_split_executors()[0].target, PaneTarget::Kube);
        app.close_split();
        app.cwd = Some("/srv".into());
        app.toggle_split(SplitOrientation::Vertical);
        assert_eq!(second(&app).cwd, None, "a pod shell starts on its own");
        app.close_split();
        assert!(app.take_pending_kube_pod_connects().is_empty(), "closed before it was served");
    }

    fn confirm_request(sid: SessionId) -> crate::event::TuiEvent {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        crate::event::TuiEvent::ConfirmationRequest {
            session_id: sid,
            command: "id".into(),
            explanation: String::new(),
            destructive: false,
            respond_to: tx,
        }
    }

    #[test]
    fn a_confirmation_waits_in_its_pane_without_taking_the_keys() {
        let mut app = app();
        app.frame_area = ratatui::layout::Rect::new(0, 0, 120, 40);
        app.toggle_split(SplitOrientation::Vertical);
        let sid = app.split.unwrap().second;
        app.handle_agent_event(confirm_request(sid));
        assert_eq!(app.active, 0, "typing goes on in the first pane");
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app.input, "a");
        assert!(second(&app).pending_confirm.is_some(), "not answered by it");

        app.focus_split_pane(SplitPane::Second);
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(app.pending_confirm.is_none());
    }

    #[test]
    fn a_confirmation_of_a_hidden_pane_comes_up() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        app.frame_area = ratatui::layout::Rect::new(0, 0, 60, 20);
        let sid = app.split.unwrap().second;
        app.handle_agent_event(confirm_request(sid));
        assert_eq!(app.sessions[app.active].id, sid);
        assert_eq!(app.split.unwrap().focus, SplitPane::Second);
    }

    #[test]
    fn cancelling_in_one_pane_leaves_the_other_running() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        let tokens = [CancellationToken::new(), CancellationToken::new()];
        for (session, token) in app.sessions.iter_mut().zip(&tokens) {
            session.cancellation = Some(token.clone());
            session.agent_running = true;
            session.mode = AppMode::Thinking;
        }
        app.focus_split_pane(SplitPane::Second);
        app.handle_key(ctrl(KeyCode::Char('c')));
        assert!(tokens[1].is_cancelled());
        assert!(!tokens[0].is_cancelled());
        assert!(app.sessions[0].agent_running);
    }

    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
    }

    /// A split shown on a terminal with room for both panes.
    fn shown_split() -> App {
        let mut app = app();
        app.frame_area = ratatui::layout::Rect::new(0, 0, 120, 40);
        app.toggle_split(SplitOrientation::Vertical);
        app
    }

    #[test]
    fn alt_arrows_move_the_focus_in_every_mode() {
        for mode in [
            AppMode::Normal,
            AppMode::Thinking,
            AppMode::Confirming,
            AppMode::PasswordInput,
            AppMode::Interactive,
        ] {
            let mut app = shown_split();
            app.mode = mode;
            app.sessions[1].mode = mode;
            for (key, active) in [
                (KeyCode::Right, 1),
                (KeyCode::Right, 1),
                (KeyCode::Left, 0),
                (KeyCode::Down, 1),
                (KeyCode::Up, 0),
            ] {
                app.handle_key(alt(key));
                assert_eq!(app.active, active, "{mode:?} {key:?}");
            }
            assert!(app.take_all_term_input().is_empty(), "nothing reached a shell");
        }
    }

    #[test]
    fn option_arrows_of_macos_terminals_work_outside_a_shell() {
        let mut app = shown_split();
        app.handle_key(alt(KeyCode::Char('f')));
        assert_eq!(app.active, 1);
        app.handle_key(alt(KeyCode::Char('b')));
        assert_eq!(app.active, 0);
        app.mode = AppMode::Interactive;
        app.handle_key(alt(KeyCode::Char('f')));
        assert_eq!(app.active, 0, "a word jump in the shell");
        assert_eq!(app.take_term_input(), Some(b"\x1bf".to_vec()));
    }

    #[test]
    fn without_a_split_alt_arrows_go_to_the_shell() {
        let mut app = app();
        app.frame_area = ratatui::layout::Rect::new(0, 0, 120, 40);
        app.mode = AppMode::Interactive;
        app.handle_key(alt(KeyCode::Left));
        assert!(app.take_term_input().is_some_and(|bytes| !bytes.is_empty()));
    }

    #[test]
    fn an_app_window_keeps_the_focus_in_its_pane() {
        let mut app = shown_split();
        app.help_overlay_visible = true;
        app.handle_key(alt(KeyCode::Right));
        assert_eq!(app.active, 0);
        assert!(app.help_overlay_visible);
    }

    #[test]
    fn keys_go_to_the_focused_pane_only() {
        let mut app = shown_split();
        let typed = |app: &mut App, text: &str| {
            for c in text.chars() {
                app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
        };
        typed(&mut app, "one");
        app.handle_key(alt(KeyCode::Right));
        typed(&mut app, "two");
        assert_eq!((app.sessions[0].input.as_str(), app.sessions[1].input.as_str()), ("one", "two"));

        // Ctrl+T, F2 and a slash command act on the second pane.
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(app.sessions[1].toggle_interactive && !app.sessions[0].toggle_interactive);
        app.sessions[1].toggle_interactive = false;
        app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
        assert_eq!(app.sessions[1].confirm_mode, CommandConfirmMode::Explain);
        assert_eq!(app.sessions[0].confirm_mode, CommandConfirmMode::Allowlist);
        app.input.clear();
        app.cursor_pos = 0;
        slash(&mut app, "/mode always");
        assert_eq!(app.sessions[1].confirm_mode, CommandConfirmMode::Always);
        assert_eq!(app.sessions[0].confirm_mode, CommandConfirmMode::Allowlist);
    }

    #[test]
    fn a_password_answers_only_the_request_of_its_own_pane() {
        let mut app = shown_split();
        let enter = || KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        // The second pane is entering an ordinary secret.
        app.handle_key(alt(KeyCode::Right));
        app.handle_key(ctrl(KeyCode::Char('p')));
        app.input = "secret-of-two".into();
        // The first one asks for an SSH connection.
        app.handle_key(alt(KeyCode::Left));
        app.input = "!ssh ops@db1.example".into();
        app.handle_key(enter());
        app.handle_key(ctrl(KeyCode::Char('p')));
        let owner = app.sessions[0].id;
        assert_eq!(app.pending_ssh_session, Some(owner));

        app.handle_key(alt(KeyCode::Right));
        app.handle_key(enter());
        assert!(app.pending_ssh_password.is_none(), "not sent to db1");
        assert!(app.pending_ssh.is_some(), "still waiting for its own");
        assert!(app.messages.iter().any(
            |m| matches!(m, ChatBlock::System(t) if t.contains("$FILAR_SECRET_1"))
        ));

        app.handle_key(alt(KeyCode::Left));
        app.input = "ssh-password".into();
        app.handle_key(enter());
        assert_eq!(app.pending_ssh_password.as_deref(), Some("ssh-password"));
        assert!(!app.ctrl_o_needs_connect);
    }

    #[test]
    fn a_closed_pane_takes_its_connection_request_with_it() {
        let mut app = shown_split();
        app.handle_key(alt(KeyCode::Right));
        app.input = "!ssh ops@db1.example".into();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.pending_ssh.is_some());
        app.handle_key(ctrl(KeyCode::Char('w')));
        assert!(app.pending_ssh.is_none() && app.pending_ssh_session.is_none());
        app.handle_key(ctrl(KeyCode::Right));
        assert!(app.split.is_some(), "nothing connects any more: split again");
    }

    #[test]
    fn escaping_one_password_entry_keeps_the_other_target() {
        let mut app = shown_split();
        let sid = app.sessions[0].id;
        app.handle_agent_event(TuiEvent::PasswordNeeded { session_id: sid, target: prod_target() });
        app.handle_key(alt(KeyCode::Right));
        app.handle_key(ctrl(KeyCode::Char('p')));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.ctrl_o_pending_target.is_some());
        app.handle_key(alt(KeyCode::Left));
        app.input = "pw".into();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.ctrl_o_needs_connect);
        assert_eq!(app.pending_ssh_password.as_deref(), Some("pw"));
    }

    #[test]
    fn closing_a_pane_in_any_state_leaves_nothing_waiting() {
        // By Ctrl+W in the pane and by the split key from the first one.
        for from_second in [true, false] {
            // The agent works and a command waits for an answer.
            let mut app = shown_split();
            let sid = app.split.unwrap().second;
            let token = CancellationToken::new();
            app.sessions[1].cancellation = Some(token.clone());
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            app.handle_agent_event(crate::event::TuiEvent::ConfirmationRequest {
                session_id: sid,
                command: "reboot".into(),
                explanation: String::new(),
                destructive: true,
                respond_to: tx,
            });
            if from_second {
                app.handle_key(alt(KeyCode::Right));
                app.handle_key(ctrl(KeyCode::Char('w')));
            } else {
                app.handle_key(ctrl(KeyCode::Right));
            }
            assert!(app.split.is_none());
            assert!(token.is_cancelled());
            assert!(!rx.try_recv().unwrap(), "denied");
            assert_eq!(app.take_closed_ids(), vec![sid]);
            assert!(!app.should_quit);

            // An open terminal.
            let mut app = shown_split();
            let sid = app.split.unwrap().second;
            app.handle_key(alt(KeyCode::Right));
            app.enter_interactive(crate::terminal::TerminalModel::new(60, 36));
            if from_second {
                app.handle_key(ctrl(KeyCode::Char('w')));
            } else {
                app.handle_key(alt(KeyCode::Left));
                app.handle_key(ctrl(KeyCode::Right));
            }
            assert!(app.split.is_none());
            assert_eq!(app.take_closed_ids(), vec![sid], "the runner closes its PTY");
            assert!(app.mode == AppMode::Normal);
        }
    }

    #[test]
    fn both_spinners_turn_while_either_agent_works() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        assert!(!app.thinking_on_screen());
        app.sessions[1].mode = AppMode::Thinking;
        assert!(app.thinking_on_screen());
        app.advance_spinners();
        assert_eq!((app.sessions[0].tick, app.sessions[1].tick), (0, 1));
        app.new_tab();
        assert!(!app.thinking_on_screen(), "another tab is shown");
    }

    #[test]
    fn a_connecting_tab_and_the_fleet_are_not_split() {
        let mut app = app();
        app.connecting = Some("local".into());
        app.toggle_split(SplitOrientation::Vertical);
        assert!(app.split.is_none());

        let mut fleet = super::super::test_fleet_app(super::super::test_fleet_view());
        let sessions = fleet.sessions.len();
        fleet.handle_key(ctrl(KeyCode::Right));
        assert!(fleet.split.is_none());
        assert_eq!(fleet.sessions.len(), sessions);
    }

    #[test]
    fn a_restored_tab_is_not_split_until_its_connect_settles() {
        let mut app = app();
        // What a restore onto a configured host leaves: no `connecting`.
        app.target_name = "~db1".into();
        app.ctrl_o_pending_tags = Some(Vec::new());
        app.toggle_split(SplitOrientation::Vertical);
        assert!(app.split.is_none());
        app.settle_pending_swap();
        app.toggle_split(SplitOrientation::Vertical);
        assert!(app.split.is_some());
    }

    #[test]
    fn the_pane_does_not_number_the_tabs() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        app.new_tab();
        app.target_name = "local".into();
        assert_eq!(app.tab_labels(), vec!["local", "local #3", "local #2"]);
        app.close_split();
        assert_eq!(app.tab_labels(), vec!["local", "local #2"]);
    }

    #[test]
    fn leaving_the_fleet_returns_to_the_focused_pane() {
        let mut app = super::super::test_fleet_app(super::super::test_fleet_view());
        app.exit_fleet();
        app.toggle_split(SplitOrientation::Vertical);
        app.focus_split_pane(SplitPane::Second);
        let pane = app.sessions[app.active].id;
        assert!(app.enter_fleet("web"));
        app.leave_fleet_view();
        assert_eq!(app.sessions[app.active].id, pane);
    }

    #[test]
    fn slash_split_takes_an_orientation() {
        for (line, want) in [
            ("/split", SplitOrientation::Vertical),
            ("/split v", SplitOrientation::Vertical),
            ("/split h", SplitOrientation::Horizontal),
            ("/split horizontal", SplitOrientation::Horizontal),
            ("/split р", SplitOrientation::Horizontal), // `h` on ЙЦУКЕН
        ] {
            let mut app = app();
            slash(&mut app, line);
            assert_eq!(app.split.map(|s| s.orientation), Some(want), "{line}");
        }
        let mut app = app();
        slash(&mut app, "/split h");
        slash(&mut app, "/split");
        assert!(app.split.is_none(), "without an argument it closes any split");
        slash(&mut app, "/split x");
        assert!(app.split.is_none());
        assert!(matches!(app.messages.last(), Some(ChatBlock::System(m)) if m.contains("/split v")));
    }
}
