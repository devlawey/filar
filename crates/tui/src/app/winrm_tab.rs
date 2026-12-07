//! WinRM tab (#711): a Windows target selected from Ctrl+O, `--target` or a
//! restored session.
//!
//! The tab runs the ordinary agent over a `WinrmExecutor` swapped in by the
//! runner, so confirmation, audit and ratings take the same path as on SSH.
//! What it does not have is said plainly: there is no interactive terminal
//! (Ctrl+T) and no SFTP for the file panels (Ctrl+G).

use filar_core::{ChatBlock, WinrmAuth, WinrmTarget, WinrmTransport};

use super::App;

/// Ctrl+T in a WinRM tab: there is no PTY over WinRM.
pub const WINRM_TERMINAL_REFUSAL: &str = "у WinRM-цели нет интерактивного терминала (Ctrl+T): \
     команды PowerShell выполняются через агента или как `!команда` с подтверждением";

/// Ctrl+G in a WinRM tab: the file panels work over SFTP, which WinRM lacks.
pub const WINRM_PANELS_REFUSAL: &str = "файловые панели (Ctrl+G) работают по SFTP, у WinRM-цели \
     его нет: попросите агента показать каталог или файл (Get-ChildItem, Get-Content)";

/// The Windows target of a WinRM tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinrmTabState {
    /// The configured target, as resolved when the tab connected.
    pub target: WinrmTarget,
    /// Whether the target is a member of a read-only host group: its
    /// executor then refuses everything outside the PowerShell allow-list.
    pub read_only: bool,
}

impl WinrmTabState {
    /// `user@host:port (HTTPS, NTLM)` — the connection line of the status
    /// bar, the agent prompt and the audit. Never carries a secret.
    pub fn info(&self) -> String {
        winrm_info(&self.target)
    }
}

/// `user@host:port (TRANSPORT, AUTH)` of a WinRM target (#711).
pub fn winrm_info(target: &WinrmTarget) -> String {
    let transport = match target.transport {
        WinrmTransport::Http => "HTTP",
        WinrmTransport::Https => "HTTPS",
    };
    let auth = match target.auth {
        WinrmAuth::Ntlm => "NTLM",
        WinrmAuth::Kerberos => "Kerberos",
        WinrmAuth::Basic => "Basic",
    };
    format!(
        "{}@{}:{} ({transport}, {auth})",
        target.username, target.host, target.port
    )
}

impl App {
    /// The active tab runs on a WinRM target.
    pub fn in_winrm_tab(&self) -> bool {
        self.winrm.is_some()
    }

    /// Refuse an action the WinRM transport does not have.
    pub(crate) fn refuse_winrm_action(&mut self, message: &str) {
        self.push_message(ChatBlock::System(message.into()));
    }

    /// Flat Ctrl+O selection index of the first WinRM target: after local,
    /// SSH targets, clusters and host groups, so their indices keep meaning.
    pub(crate) fn winrm_selection_base(&self) -> usize {
        1 + self.ssh_targets.len() + self.kube_clusters.len() + self.host_groups.len()
    }

    /// Move the active tab to the local machine through the ordinary Ctrl+O
    /// path, so the runner swaps the executor and deletes a WinRM shell
    /// (review of #711). Used when a restore leaves the tab with no remote
    /// target to run on.
    pub(crate) fn leave_remote_for_local(&mut self) {
        self.host_select_query.clear();
        self.host_select_tag_filter = None;
        self.host_select_for_panel = None;
        self.host_select_index = 0;
        self.select_host();
    }

    /// Select the configured WinRM target `name` for the active tab, the way
    /// Ctrl+O does: `--target`, the launcher and a restored session use it.
    /// Unknown names are reported in the feed and change nothing.
    pub fn connect_winrm_by_name(&mut self, name: &str) {
        match self.winrm_targets.iter().position(|t| t.name == name) {
            Some(i) => {
                // The same path as Enter in the overlay, over the full,
                // unfiltered list.
                self.host_select_query.clear();
                self.host_select_tag_filter = None;
                self.host_select_for_panel = None;
                self.host_select_index = self.winrm_selection_base() + i;
                self.select_host();
            }
            None => self.push_error(format!(
                "WinRM target '{name}' is not configured in [[winrm_targets]]"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppMode, HostSelectRow};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    pub(crate) fn win_target(name: &str, tags: &[&str]) -> WinrmTarget {
        WinrmTarget {
            name: name.into(),
            host: format!("{name}.corp.local"),
            port: 5986,
            transport: WinrmTransport::Https,
            auth: WinrmAuth::Ntlm,
            username: "CORP\\admin".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            ..WinrmTarget::default()
        }
    }

    fn app_with_winrm() -> App {
        let mut app = App::new("test".into(), filar_core::CommandConfirmMode::Always);
        app.winrm_targets = vec![win_target("dc01", &["win", "prod"]), win_target("fs01", &[])];
        app
    }

    /// The tab after the runner reported the swap.
    fn connected(app: &mut App, i: usize) {
        let target = app.winrm_targets[i].clone();
        app.ssh_info = None;
        app.kube = None;
        app.winrm = Some(WinrmTabState {
            target: target.clone(),
            read_only: false,
        });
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
    fn info_names_account_endpoint_transport_and_auth() {
        let target = win_target("dc01", &[]);
        assert_eq!(winrm_info(&target), "CORP\\admin@dc01.corp.local:5986 (HTTPS, NTLM)");
        let mut http = target;
        http.transport = WinrmTransport::Http;
        http.port = 5985;
        http.auth = WinrmAuth::Kerberos;
        assert_eq!(winrm_info(&http), "CORP\\admin@dc01.corp.local:5985 (HTTP, Kerberos)");
    }

    #[test]
    fn winrm_targets_are_listed_after_the_groups_with_their_own_indices() {
        let app = app_with_winrm();
        let rows = app.host_select_rows();
        let base = app.winrm_selection_base();
        assert_eq!(base, 1, "no SSH targets, clusters or groups in this app");
        let header = rows
            .iter()
            .position(|r| matches!(r, HostSelectRow::WinrmHeader { count: 2 }))
            .expect("a WinRM section header");
        assert_eq!(
            rows[header + 1],
            HostSelectRow::Winrm { target: 0, selection: base }
        );
        assert_eq!(
            rows[header + 2],
            HostSelectRow::Winrm { target: 1, selection: base + 1 }
        );
    }

    #[test]
    fn search_and_tag_filter_reach_winrm_targets() {
        let mut app = app_with_winrm();
        let only_dc = app.host_select_rows_filtered("dc0", None);
        assert!(only_dc.contains(&HostSelectRow::Winrm { target: 0, selection: 1 }));
        assert!(!only_dc.iter().any(|r| matches!(r, HostSelectRow::Winrm { target: 1, .. })));
        app.host_select_tag_filter = Some("prod".into());
        let tagged = app.host_select_rows();
        assert!(tagged.contains(&HostSelectRow::Winrm { target: 0, selection: 1 }));
        assert!(!tagged.iter().any(|r| matches!(r, HostSelectRow::Winrm { target: 1, .. })));
    }

    #[test]
    fn winrm_targets_are_not_file_panel_sources() {
        let mut app = app_with_winrm();
        app.host_select_for_panel = Some(crate::file_panels::Side::Right);
        assert!(!app
            .host_select_rows()
            .iter()
            .any(|r| matches!(r, HostSelectRow::Winrm { .. } | HostSelectRow::WinrmHeader { .. })));
    }

    #[test]
    fn selecting_a_winrm_target_queues_the_connect_and_folds_its_tags() {
        let mut app = app_with_winrm();
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: filar_core::CommandConfirmMode::Always,
        }];
        app.sessions[0].confirm_mode = filar_core::CommandConfirmMode::Never;
        app.confirm_mode = filar_core::CommandConfirmMode::Never;
        app.connect_winrm_by_name("dc01");
        assert_eq!(app.ctrl_o_selection, Some(app.winrm_selection_base()));
        assert!(app.ctrl_o_needs_connect, "the runner opens the WinRM executor");
        assert_eq!(app.target_name, "~dc01", "pending label until the swap lands");
        assert_eq!(
            app.confirm_mode,
            filar_core::CommandConfirmMode::Always,
            "a prod-tagged Windows target tightens the gate before it connects"
        );
        assert!(app.winrm.is_none(), "the tab is WinRM only once the swap lands");
    }

    #[test]
    fn unknown_winrm_name_changes_nothing() {
        let mut app = app_with_winrm();
        app.connect_winrm_by_name("nope");
        assert!(!app.ctrl_o_needs_connect);
        assert!(app.ctrl_o_selection.is_none());
    }

    #[test]
    fn connected_tab_reports_its_tags_and_keeps_the_floor() {
        let mut app = app_with_winrm();
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: filar_core::CommandConfirmMode::Always,
        }];
        app.sessions[0].confirm_mode = filar_core::CommandConfirmMode::Never;
        connected(&mut app, 0);
        assert_eq!(app.active_ssh_tags(), vec!["win".to_string(), "prod".to_string()]);
        assert_eq!(app.confirm_mode, filar_core::CommandConfirmMode::Always);
        assert_eq!(app.format_tags_segment(40).as_deref(), Some("[win,prod]"));
    }

    #[test]
    fn ctrl_t_is_refused_with_what_to_use_instead() {
        let mut app = app_with_winrm();
        connected(&mut app, 1);
        app.handle_key(ctrl('t'));
        assert!(!app.toggle_interactive, "no terminal is opened");
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(last_system(&app), WINRM_TERMINAL_REFUSAL);
    }

    #[test]
    fn ctrl_g_is_refused_with_what_to_use_instead() {
        let mut app = app_with_winrm();
        connected(&mut app, 1);
        app.handle_key(ctrl('g'));
        assert!(app.file_panels.is_none(), "no panels are opened");
        assert_eq!(last_system(&app), WINRM_PANELS_REFUSAL);
    }

    #[test]
    fn restored_winrm_session_reconnects_by_configured_name() {
        let mut app = app_with_winrm();
        let saved: filar_core::Session = serde_json::from_str(
            r#"{"id":"1","timestamp":"t","target":"fs01","messages":[],"winrm":"fs01"}"#,
        )
        .expect("a saved WinRM session parses");
        app.apply_loaded_session(saved);
        assert!(app.ctrl_o_needs_connect, "the restore reconnects through Ctrl+O");
        assert_eq!(app.ctrl_o_selection, Some(app.winrm_selection_base() + 1));
    }

    #[test]
    fn restored_winrm_session_with_a_removed_target_goes_local_and_says_so() {
        let mut app = app_with_winrm();
        let saved: filar_core::Session = serde_json::from_str(
            r#"{"id":"1","timestamp":"t","target":"gone","messages":[],"winrm":"gone"}"#,
        )
        .expect("a saved WinRM session parses");
        app.apply_loaded_session(saved);
        assert_eq!(
            app.ctrl_o_selection,
            Some(0),
            "the tab leaves the previous host instead of continuing there"
        );
        assert!(app.messages.iter().any(|b| matches!(
            b,
            ChatBlock::Error(text) if text.contains("'gone' from the saved session is not configured")
        )));
        assert_eq!(
            app.connecting.as_deref(),
            Some("test"),
            "a failed swap gives back the label of the host the tab still runs on"
        );
    }

    /// Until the WinRM executor is swapped in — at start-up the tab still
    /// holds the local placeholder — nothing is sent from the tab: the
    /// general connecting gate covers WinRM too (review of #711).
    #[test]
    fn input_waits_while_the_winrm_target_is_swapped_in() {
        let mut app = app_with_winrm();
        app.connect_winrm_by_name("dc01");
        assert!(app.connecting.is_some());
        for text in ["!Get-Service", "что с дисками?"] {
            app.input = text.into();
            app.cursor_pos = text.chars().count();
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(app.input, text, "the input stays for a retry");
            assert!(!app.agent_running, "nothing is sent for {text}");
            assert!(last_system(&app).starts_with("Still connecting to dc01"));
        }
    }

    #[test]
    fn restoring_a_local_session_over_a_winrm_tab_switches_it_to_local() {
        let mut app = app_with_winrm();
        connected(&mut app, 0);
        let saved: filar_core::Session = serde_json::from_str(
            r#"{"id":"1","timestamp":"t","target":"local","messages":[]}"#,
        )
        .expect("a saved local session parses");
        app.apply_loaded_session(saved);
        assert!(app.ctrl_o_needs_connect, "the runner swaps the WinRM executor out");
        assert_eq!(app.ctrl_o_selection, Some(0), "to the local machine");
    }

    #[test]
    fn audit_journals_the_winrm_target_like_a_host() {
        let mut app = app_with_winrm();
        connected(&mut app, 0);
        let target = crate::audit::session_target(app.active_session(), &[]);
        assert_eq!(target.kind, "winrm");
        assert_eq!(target.name, "dc01");
        assert_eq!(
            target.host.as_deref(),
            Some("CORP\\admin@dc01.corp.local:5986 (HTTPS, NTLM)")
        );
        assert_eq!(target.tags, vec!["win".to_string(), "prod".to_string()]);
    }

    #[test]
    fn ctrl_o_cursor_starts_on_the_connected_winrm_target() {
        let mut app = app_with_winrm();
        connected(&mut app, 1);
        app.handle_key(ctrl('o'));
        assert!(app.host_select_visible);
        assert_eq!(app.host_select_index, app.winrm_selection_base() + 1);
    }
}
