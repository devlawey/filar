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
//! The second pane has no executor until the runner gives it one: its id
//! waits in [`App::pending_split_executors`] (#729). A session without an
//! executor refuses to run anything, so nothing can go to a wrong host.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use filar_core::ChatBlock;

use super::{App, AppMode, KubePodTabState, KubeTabState, NetTabState, Session, SessionId};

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
        copy.cwd = self.cwd.clone();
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
        self.pending_split_executors.push(second);
        self.split = Some(SplitState {
            orientation,
            first,
            second,
            focus: SplitPane::First,
        });
        self.push_message(ChatBlock::System(format!(
            "Вкладка разделена {}. Та же команда закрывает вторую панель.",
            orientation.describe()
        )));
        self.scroll = 0;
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
            self.sessions.remove(idx);
            self.closed_ids.push(split.second);
        }
        self.replay_runs.remove(&split.second);
        self.pending_split_executors.retain(|id| *id != split.second);
        self.split = None;
        self.active = self.find_session_idx(back_to).unwrap_or(0);
        self.sync_confirm_mode();
    }

    /// Take the second panes waiting for an executor (for the runner, #729).
    pub fn take_pending_split_executors(&mut self) -> Vec<SessionId> {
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
        assert_eq!(pane.target_name, "db1");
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

    #[test]
    fn the_runner_is_asked_for_an_executor_once() {
        let mut app = app();
        app.toggle_split(SplitOrientation::Vertical);
        let sid = app.split.unwrap().second;
        assert!(app.take_pending_local_executors().is_empty(), "not a local tab");
        assert_eq!(app.take_pending_split_executors(), vec![sid]);
        app.close_split();
        app.toggle_split(SplitOrientation::Vertical);
        app.close_split();
        assert!(app.take_pending_split_executors().is_empty(), "closed before it was served");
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
