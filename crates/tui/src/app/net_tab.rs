//! Network-device tab (#717): a switch or router from `[[net_targets]]`,
//! selected from Ctrl+O, `--target net/<name>` or a restored session.
//!
//! The tab runs the ordinary agent (in its network mode, #716) over a
//! `PromptExecutor` swapped in by the runner, so confirmation, audit and
//! ratings take the same path as on SSH. What a device does not have is
//! said plainly: no interactive terminal through filar (Ctrl+T) and no file
//! panels (Ctrl+G). Nothing is sent to the device on its own: the model and
//! version in the status bar appear once the vendor's version command
//! (`show version`, `/system resource print`) has run through the usual
//! confirmation, and privileged mode is entered only by `!enable`.

use filar_core::{ChatBlock, NetTarget, NetVendor};
use filar_transport::{DeviceInfo, PromptProfile};

use super::App;

/// Ctrl+T in a network tab.
pub const NET_TERMINAL_REFUSAL: &str = "у сетевого устройства нет интерактивного терминала \
     в filar (Ctrl+T): команды CLI выполняются через агента или как `!команда` с подтверждением";

/// Ctrl+G in a network tab.
pub const NET_PANELS_REFUSAL: &str = "файловые панели (Ctrl+G) работают по SFTP с POSIX-хостом; \
     у сетевого устройства их нет: попросите агента показать каталог (`dir`, `file list`, \
     `/file print`)";

/// `!enable` in a tab whose vendor has no privileged mode.
pub const NET_NO_ENABLE: &str = "у этого вендора нет отдельного привилегированного режима \
     (enable): права определяются ролью учётной записи";

/// `!enable` on a target without `enable_secret_name`.
pub const NET_ENABLE_NO_SECRET: &str = "для перехода в enable укажите `enable_secret_name` у цели \
     в [[net_targets]]: секрет берётся из хранилища по имени, в конфиге значения нет";

/// The network device of a tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetTabState {
    /// The configured target, as resolved when the tab connected.
    pub target: NetTarget,
    /// Member of a read-only host group: the executor refuses everything
    /// outside the vendor's read-only catalog.
    pub read_only: bool,
    /// Model and version, once the vendor's version command has run.
    pub device: DeviceInfo,
    /// Privileged mode was entered with `!enable` in this connection.
    pub privileged: bool,
}

impl NetTabState {
    /// A freshly connected device: nothing known beyond the config.
    pub fn new(target: NetTarget, read_only: bool) -> Self {
        Self {
            target,
            read_only,
            device: DeviceInfo::default(),
            privileged: false,
        }
    }

    /// `user@host:port (Cisco IOS-XE)` — the connection line of the agent
    /// prompt and the audit. Never carries a secret.
    pub fn info(&self) -> String {
        net_info(&self.target)
    }

    /// The vendor's version command, whose output fills [`device`](Self::device).
    pub fn identify_command(&self) -> Option<String> {
        PromptProfile::for_vendor(self.target.vendor)
            .identify
            .map(|spec| spec.command)
    }

    /// Take the model and version from the output of `command`, if it is
    /// the vendor's version command. `true` when something was learned.
    pub fn learn_from(&mut self, command: &str, output: &str) -> bool {
        let Some(spec) = PromptProfile::for_vendor(self.target.vendor).identify else {
            return false;
        };
        if command.trim() != spec.command {
            return false;
        }
        let info = spec.parse(output);
        if info.model.is_none() && info.version.is_none() {
            return false;
        }
        self.device = info;
        true
    }
}

/// Human name of a vendor.
pub fn vendor_label(vendor: NetVendor) -> &'static str {
    match vendor {
        NetVendor::Ios => "Cisco IOS",
        NetVendor::Iosxe => "Cisco IOS-XE",
        NetVendor::Nxos => "Cisco NX-OS",
        NetVendor::Junos => "Juniper Junos",
        NetVendor::Routeros => "MikroTik RouterOS",
    }
}

/// `user@host:port (Cisco IOS-XE)` of a network target (#717).
pub fn net_info(target: &NetTarget) -> String {
    format!(
        "{}@{}:{} ({})",
        target.username,
        target.host,
        target.port,
        vendor_label(target.vendor)
    )
}

impl App {
    /// The active tab runs on a network device.
    pub fn in_net_tab(&self) -> bool {
        self.net.is_some()
    }

    /// Refuse an action a network device does not have.
    pub(crate) fn refuse_net_action(&mut self, message: &str) {
        self.push_message(ChatBlock::System(message.into()));
    }

    /// Flat Ctrl+O selection index of the first network target: after
    /// every WinRM target, so all earlier indices keep their meaning.
    pub(crate) fn net_selection_base(&self) -> usize {
        self.winrm_selection_base() + self.winrm_targets.len()
    }

    /// Select the configured network target `name` for the active tab, the
    /// way Ctrl+O does (`--target`, the launcher, a restored session).
    /// Unknown names are reported and change nothing.
    pub fn connect_net_by_name(&mut self, name: &str) {
        match self.net_targets.iter().position(|t| t.name == name) {
            Some(i) => {
                self.host_select_query.clear();
                self.host_select_tag_filter = None;
                self.host_select_for_panel = None;
                self.host_select_index = self.net_selection_base() + i;
                self.select_host();
            }
            None => self.push_error(format!(
                "network target '{name}' is not configured in [[net_targets]]"
            )),
        }
    }

    /// `!enable` in a network tab: checked here, carried out by the runner
    /// (the secret is looked up there and never reaches the app). `true`
    /// when the request was queued.
    pub(crate) fn request_net_enable(&mut self) -> bool {
        let Some(target) = self.net.as_ref().map(|n| n.target.clone()) else {
            return false;
        };
        if PromptProfile::for_vendor(target.vendor).enable.is_none() {
            self.refuse_net_action(NET_NO_ENABLE);
            return false;
        }
        let Some(secret_name) = target.enable_secret_name.clone() else {
            self.refuse_net_action(NET_ENABLE_NO_SECRET);
            return false;
        };
        self.pending_net_enable = true;
        self.push_message(ChatBlock::System(format!(
            "Переход в привилегированный режим на {}: секрет `{secret_name}` берётся из хранилища.",
            target.name
        )));
        true
    }

    /// The vendor's version command ran in this tab: fill the status bar.
    pub(crate) fn learn_net_device(&mut self, session_id: super::SessionId, command: &str, output: &str) {
        let Some(idx) = self.find_session_idx(session_id) else {
            return;
        };
        let learned = if idx == self.active {
            self.net.as_mut().is_some_and(|n| n.learn_from(command, output))
        } else {
            self.sessions[idx]
                .net
                .as_mut()
                .is_some_and(|n| n.learn_from(command, output))
        };
        if learned && idx == self.active {
            if let Some(net) = &self.net {
                let model = net.device.model.as_deref().unwrap_or("?");
                let version = net.device.version.as_deref().unwrap_or("?");
                self.push_message(ChatBlock::System(format!(
                    "{}: {model}, {version}",
                    vendor_label(net.target.vendor)
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::HostSelectRow;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    pub(crate) fn net_target(name: &str, vendor: NetVendor, tags: &[&str]) -> NetTarget {
        let mut t = NetTarget::new(name, format!("{name}.net.local"), vendor, "netops");
        t.tags = tags.iter().map(|s| s.to_string()).collect();
        t
    }

    fn app_with_net() -> App {
        let mut app = App::new("test".into(), filar_core::CommandConfirmMode::Always);
        app.winrm_targets = vec![filar_core::WinrmTarget {
            name: "dc01".into(),
            host: "dc01.corp.local".into(),
            username: "admin".into(),
            ..filar_core::WinrmTarget::default()
        }];
        app.net_targets = vec![
            net_target("core-sw1", NetVendor::Iosxe, &["core", "prod"]),
            net_target("edge-rb", NetVendor::Routeros, &[]),
        ];
        app
    }

    fn connected(app: &mut App, i: usize) {
        let target = app.net_targets[i].clone();
        app.ssh_info = None;
        app.kube = None;
        app.winrm = None;
        app.net = Some(NetTabState::new(target.clone(), false));
        app.target_name = target.name;
        app.settle_pending_swap();
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn last_system(app: &App) -> String {
        app.messages
            .iter()
            .rev()
            .find_map(|b| match b {
                ChatBlock::System(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn info_names_account_endpoint_and_vendor() {
        let t = net_target("core-sw1", NetVendor::Iosxe, &[]);
        assert_eq!(net_info(&t), "netops@core-sw1.net.local:22 (Cisco IOS-XE)");
    }

    #[test]
    fn net_targets_are_listed_after_winrm_with_their_own_indices() {
        let app = app_with_net();
        let rows = app.host_select_rows();
        let base = app.net_selection_base();
        assert_eq!(base, app.winrm_selection_base() + 1);
        let header = rows
            .iter()
            .position(|r| matches!(r, HostSelectRow::NetHeader { count: 2 }))
            .expect("a network section header");
        assert_eq!(rows[header + 1], HostSelectRow::Net { target: 0, selection: base });
        assert_eq!(rows[header + 2], HostSelectRow::Net { target: 1, selection: base + 1 });
    }

    #[test]
    fn search_and_tag_filter_reach_net_targets_but_not_file_panels() {
        let mut app = app_with_net();
        let only = app.host_select_rows_filtered("edge", None);
        assert!(only.iter().any(|r| matches!(r, HostSelectRow::Net { target: 1, .. })));
        assert!(!only.iter().any(|r| matches!(r, HostSelectRow::Net { target: 0, .. })));
        app.host_select_tag_filter = Some("prod".into());
        let tagged = app.host_select_rows();
        assert!(tagged.iter().any(|r| matches!(r, HostSelectRow::Net { target: 0, .. })));
        assert!(!tagged.iter().any(|r| matches!(r, HostSelectRow::Net { target: 1, .. })));
        app.host_select_tag_filter = None;
        app.host_select_for_panel = Some(crate::file_panels::Side::Right);
        assert!(!app
            .host_select_rows()
            .iter()
            .any(|r| matches!(r, HostSelectRow::Net { .. } | HostSelectRow::NetHeader { .. })));
    }

    #[test]
    fn selecting_a_net_target_queues_the_connect_and_folds_its_tags() {
        let mut app = app_with_net();
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: filar_core::CommandConfirmMode::Always,
        }];
        app.sessions[0].confirm_mode = filar_core::CommandConfirmMode::Never;
        app.confirm_mode = filar_core::CommandConfirmMode::Never;
        app.connect_net_by_name("core-sw1");
        assert_eq!(app.ctrl_o_selection, Some(app.net_selection_base()));
        assert!(app.ctrl_o_needs_connect, "the runner opens the device session");
        assert_eq!(app.target_name, "~core-sw1");
        assert_eq!(app.confirm_mode, filar_core::CommandConfirmMode::Always);
        assert!(app.net.is_none(), "a network tab only once the swap lands");
    }

    #[test]
    fn unknown_net_name_changes_nothing() {
        let mut app = app_with_net();
        app.connect_net_by_name("nope");
        assert!(!app.ctrl_o_needs_connect);
        assert!(app.ctrl_o_selection.is_none());
    }

    #[test]
    fn connected_tab_reports_tags_and_refuses_terminal_and_panels() {
        let mut app = app_with_net();
        connected(&mut app, 0);
        assert_eq!(app.active_ssh_tags(), vec!["core".to_string(), "prod".to_string()]);
        app.handle_key(ctrl('t'));
        assert!(!app.toggle_interactive);
        assert_eq!(last_system(&app), NET_TERMINAL_REFUSAL);
        app.handle_key(ctrl('g'));
        assert_eq!(last_system(&app), NET_PANELS_REFUSAL);
    }

    #[test]
    fn version_output_fills_model_and_version_only_for_the_version_command() {
        let mut state = NetTabState::new(net_target("edge-rb", NetVendor::Routeros, &[]), false);
        assert_eq!(state.identify_command().as_deref(), Some("/system resource print"));
        let out = "   version: 7.12.1 (stable)\n board-name: CHR\n";
        assert!(!state.learn_from("/ip address print", out), "other commands are ignored");
        assert!(state.learn_from("/system resource print", out));
        assert_eq!(state.device.model.as_deref(), Some("CHR"));
        assert_eq!(state.device.version.as_deref(), Some("7.12.1 (stable)"));
    }

    fn saved(net: Option<&str>) -> filar_core::Session {
        filar_core::Session {
            id: "1".into(),
            timestamp: "t".into(),
            target: "core-sw1".into(),
            net: net.map(Into::into),
            ..serde_json::from_str(r#"{"id":"1","timestamp":"t","target":"t","messages":[]}"#)
                .unwrap()
        }
    }

    #[test]
    fn restored_network_session_reconnects_by_name_or_falls_back_to_local() {
        let mut app = app_with_net();
        app.apply_loaded_session(saved(Some("edge-rb")));
        assert_eq!(app.ctrl_o_selection, Some(app.net_selection_base() + 1));
        assert!(app.ctrl_o_needs_connect);

        let mut app = app_with_net();
        connected(&mut app, 0);
        app.apply_loaded_session(saved(Some("gone")));
        assert_eq!(app.ctrl_o_selection, Some(0), "back to local");
        assert!(app
            .messages
            .iter()
            .any(|b| matches!(b, ChatBlock::Error(e) if e.contains("'gone'"))));
    }

    #[test]
    fn bang_enable_is_a_request_not_a_device_command() {
        let mut app = app_with_net();
        connected(&mut app, 0);
        app.net.as_mut().unwrap().target.enable_secret_name = Some("core-enable".into());
        for c in "!enable".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.pending_net_enable);
        assert!(!app.agent_running, "nothing was sent through the agent path");
        assert!(app.input.is_empty());
    }

    #[test]
    fn enable_needs_a_vendor_mode_and_a_secret_name() {
        let mut app = app_with_net();
        connected(&mut app, 1); // RouterOS: no enable
        assert!(!app.request_net_enable());
        assert_eq!(last_system(&app), NET_NO_ENABLE);
        connected(&mut app, 0); // IOS-XE without enable_secret_name
        assert!(!app.request_net_enable());
        assert_eq!(last_system(&app), NET_ENABLE_NO_SECRET);
        app.net.as_mut().unwrap().target.enable_secret_name = Some("core-enable".into());
        assert!(app.request_net_enable());
        assert!(app.pending_net_enable);
        assert!(last_system(&app).contains("core-enable"));
    }

    #[test]
    fn a_reconnect_clears_the_enable_badge_and_never_sets_it() {
        let mut app = app_with_net();
        connected(&mut app, 0);
        let sid = app.sessions[app.active].id;
        // Not privileged: nothing to clear, nothing said.
        let before = app.messages.len();
        app.net_privilege_lost(sid);
        assert_eq!(app.messages.len(), before);
        app.net.as_mut().unwrap().privileged = true;
        app.net_privilege_lost(sid);
        assert!(!app.net.as_ref().unwrap().privileged);
        assert!(last_system(&app).contains("!enable"));
    }

    #[test]
    fn an_enable_failure_is_a_note_that_leaves_a_running_turn_alone() {
        let mut app = app_with_net();
        connected(&mut app, 0);
        let sid = app.sessions[app.active].id;
        app.agent_running = true;
        app.handle_agent_event(crate::event::TuiEvent::Notice { session_id: sid, text: "enable failed: no secret".into() });
        assert!(app.agent_running, "the turn keeps running and cancellable");
        assert_eq!(last_system(&app), "enable failed: no secret");
    }

    #[test]
    fn moving_to_a_cluster_closes_the_device_session_even_from_the_chooser() {
        let mut app = app_with_net();
        connected(&mut app, 0);
        let sid = app.sessions[app.active].id;
        let cluster = filar_core::KubeCluster {
            name: "prod-eu".into(),
            context: "ctx".into(),
            namespaces: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        // With namespaces the chooser opens and nothing is connected yet.
        app.activate_kube_target(cluster);
        assert!(app.net.is_none());
        assert_eq!(app.take_pending_net_releases(), [sid]);
        assert!(app.take_pending_net_releases().is_empty(), "released once");
    }

    #[test]
    fn ctrl_o_to_a_cluster_closes_the_device_session_whether_the_chooser_is_confirmed_or_not() {
        for confirm in [true, false] {
            let mut app = app_with_net();
            app.kube_clusters = vec![filar_core::KubeCluster {
                name: "prod-eu".into(),
                context: "ctx".into(),
                namespaces: vec!["a".into(), "b".into()],
                ..Default::default()
            }];
            connected(&mut app, 0);
            let sid = app.sessions[app.active].id;
            app.handle_key(ctrl('o'));
            app.host_select_index = 1 + app.ssh_targets.len();
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(app.kube_namespace_select.is_some(), "the chooser is open");
            let key = if confirm { KeyCode::Enter } else { KeyCode::Esc };
            app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
            assert!(app.net.is_none(), "confirm={confirm}");
            assert_eq!(app.take_pending_net_releases(), [sid], "confirm={confirm}");
        }
    }

    #[test]
    fn restoring_a_local_session_after_the_device_was_detached_reconnects_local() {
        let mut app = app_with_net();
        app.kube_clusters = vec![filar_core::KubeCluster {
            name: "prod-eu".into(),
            context: "ctx".into(),
            namespaces: vec!["a".into(), "b".into()],
            ..Default::default()
        }];
        connected(&mut app, 0);
        // Ctrl+O → cluster → Esc in the chooser: the executor is detached.
        app.handle_key(ctrl('o'));
        app.host_select_index = 1 + app.ssh_targets.len();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.executor_detached);
        app.ctrl_o_needs_connect = false;
        // F3 restore of a local session asks the runner for a local executor.
        app.apply_loaded_session(filar_core::Session {
            folded_history: Vec::new(),
            id: "1".into(),
            timestamp: "t".into(),
            target: "local".into(),
            llm_profile: None,
            messages: Vec::new(),
            input_history: Vec::new(),
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: None,
            per_profile: std::collections::HashMap::new(),
            last_served_model: None,
            model_per_profile: std::collections::HashMap::new(),
            ssh_info: None,
            model: None,
            api_base_url: None,
            confirm_mode: None,
            fleet: None,
            kube: None,
            winrm: None,
            net: None,
            db: None,
        });
        assert!(app.ctrl_o_needs_connect, "a local connect is queued");
        assert_eq!(app.target_name, "~local");
    }
}
