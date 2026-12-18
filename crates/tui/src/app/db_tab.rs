//! Database tab (#724): a database from `[[db_targets]]`, selected from
//! Ctrl+O, `--target db/<name>`, the launcher or a restored session.
//!
//! The tab runs the ordinary agent in its database mode (#722, #724) over a
//! database executor swapped in by the runner: the DBA prompt, the SQL gate
//! (a write is confirmed in every mode, a destructive query is flagged),
//! arbiter, rating and audit take the same path as on SSH. The connection
//! goes through an SSH tunnel on the target's `ssh_target`; nothing is
//! installed or started on either side. What a database does not have is
//! said plainly: no interactive terminal through filar (Ctrl+T) and no file
//! panels (Ctrl+G).

use filar_agent::SqlTarget;
use filar_core::{ChatBlock, DbEngine, DbTarget};

use super::App;

/// Ctrl+T in a database tab.
pub const DB_TERMINAL_REFUSAL: &str = "у базы данных нет интерактивного терминала в filar \
     (Ctrl+T): запросы выполняются через агента или как `!SQL`";

/// Ctrl+G in a database tab.
pub const DB_PANELS_REFUSAL: &str = "файловые панели (Ctrl+G) работают по SFTP с POSIX-хостом; \
     у базы данных их нет: откройте SSH-цель туннеля в отдельной вкладке";

/// The database of a tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbTabState {
    /// The configured target, as resolved when the tab connected.
    pub target: DbTarget,
    /// Member of a read-only host group: every query runs in a read-only
    /// transaction and the server refuses writes. Otherwise reads still run
    /// read-only and only a confirmed write uses a writable connection.
    pub read_only: bool,
}

impl DbTabState {
    /// A freshly connected database.
    pub fn new(target: DbTarget, read_only: bool) -> Self {
        Self { target, read_only }
    }

    /// `user@host:port/database via ssh-target` — the connection line of
    /// the agent prompt, the arbiter and the audit. Never carries a secret.
    pub fn info(&self) -> String {
        db_info(&self.target)
    }

    /// What the agent's SQL gate, arbiter and rating are told.
    pub fn sql_target(&self) -> SqlTarget {
        SqlTarget {
            engine: self.target.engine,
            database: self
                .target
                .database
                .clone()
                .unwrap_or_else(|| "(no default database)".into()),
            info: self.info(),
            tags: self.target.tags.clone(),
        }
    }
}

/// Human name of an engine.
pub fn engine_label(engine: DbEngine) -> &'static str {
    match engine {
        DbEngine::Postgres => "PostgreSQL",
        DbEngine::Mysql => "MySQL",
    }
}

/// `user@host:port/database via ssh-target (PostgreSQL)` of a database
/// target (#724).
pub fn db_info(target: &DbTarget) -> String {
    let database = target
        .database
        .as_deref()
        .map(|db| format!("/{db}"))
        .unwrap_or_default();
    format!(
        "{}@{}:{}{database} via {} ({})",
        target.user,
        target.host,
        target.port,
        target.ssh_target,
        engine_label(target.engine)
    )
}

impl App {
    /// The active tab runs on a database.
    pub fn in_db_tab(&self) -> bool {
        self.db.is_some()
    }

    /// Refuse an action a database does not have.
    pub(crate) fn refuse_db_action(&mut self, message: &str) {
        self.push_message(ChatBlock::System(message.into()));
    }

    /// Flat Ctrl+O selection index of the first database target: after
    /// every network target, so all earlier indices keep their meaning.
    pub(crate) fn db_selection_base(&self) -> usize {
        self.net_selection_base() + self.net_targets.len()
    }

    /// Select the configured database target `name` for the active tab, the
    /// way Ctrl+O does (`--target`, the launcher, a restored session).
    /// Unknown names are reported and change nothing.
    pub fn connect_db_by_name(&mut self, name: &str) {
        match self.db_targets.iter().position(|t| t.name == name) {
            Some(i) => {
                self.host_select_query.clear();
                self.host_select_tag_filter = None;
                self.host_select_for_panel = None;
                self.host_select_index = self.db_selection_base() + i;
                self.select_host();
            }
            None => self.push_error(format!(
                "database target '{name}' is not configured in [[db_targets]]"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::HostSelectRow;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    pub(crate) fn db_target(name: &str, engine: DbEngine, tags: &[&str]) -> DbTarget {
        let mut t = DbTarget::new(name, engine, format!("{name}.db.local"), "app", "bastion");
        t.database = Some("shop".into());
        t.tags = tags.iter().map(|s| s.to_string()).collect();
        t
    }

    fn app_with_db() -> App {
        let mut app = App::new("test".into(), filar_core::CommandConfirmMode::Always);
        app.net_targets = vec![filar_core::NetTarget::new(
            "core-sw1",
            "10.0.0.2",
            filar_core::NetVendor::Iosxe,
            "netops",
        )];
        app.db_targets = vec![
            db_target("shop-db", DbEngine::Postgres, &["db", "prod"]),
            db_target("legacy", DbEngine::Mysql, &[]),
        ];
        app
    }

    fn connected(app: &mut App, i: usize) {
        let target = app.db_targets[i].clone();
        app.ssh_info = None;
        app.kube = None;
        app.winrm = None;
        app.net = None;
        app.db = Some(DbTabState::new(target.clone(), false));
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
    fn info_names_account_endpoint_database_tunnel_and_engine() {
        let t = db_target("shop-db", DbEngine::Postgres, &[]);
        assert_eq!(
            db_info(&t),
            "app@shop-db.db.local:5432/shop via bastion (PostgreSQL)"
        );
        let mut m = db_target("legacy", DbEngine::Mysql, &[]);
        m.database = None;
        assert_eq!(db_info(&m), "app@legacy.db.local:3306 via bastion (MySQL)");
    }

    #[test]
    fn sql_target_carries_engine_database_and_tags() {
        let state = DbTabState::new(db_target("shop-db", DbEngine::Postgres, &["prod"]), false);
        let sql = state.sql_target();
        assert_eq!(sql.engine, DbEngine::Postgres);
        assert_eq!(sql.database, "shop");
        assert_eq!(sql.tags, vec!["prod"]);
        assert!(sql.info.contains("via bastion"));
    }

    #[test]
    fn db_targets_are_listed_after_net_with_their_own_indices() {
        let app = app_with_db();
        let rows = app.host_select_rows();
        let base = app.db_selection_base();
        assert_eq!(base, app.net_selection_base() + 1);
        let header = rows
            .iter()
            .position(|r| matches!(r, HostSelectRow::DbHeader { count: 2 }))
            .expect("a database section header");
        assert_eq!(rows[header + 1], HostSelectRow::Db { target: 0, selection: base });
        assert_eq!(rows[header + 2], HostSelectRow::Db { target: 1, selection: base + 1 });
    }

    #[test]
    fn search_and_tag_filter_reach_db_targets_but_not_file_panels() {
        let mut app = app_with_db();
        let only = app.host_select_rows_filtered("legacy", None);
        assert!(only.iter().any(|r| matches!(r, HostSelectRow::Db { target: 1, .. })));
        assert!(!only.iter().any(|r| matches!(r, HostSelectRow::Db { target: 0, .. })));
        let by_engine = app.host_select_rows_filtered("mysql", None);
        assert!(by_engine.iter().any(|r| matches!(r, HostSelectRow::Db { target: 1, .. })));
        app.host_select_tag_filter = Some("prod".into());
        let tagged = app.host_select_rows();
        assert!(tagged.iter().any(|r| matches!(r, HostSelectRow::Db { target: 0, .. })));
        assert!(!tagged.iter().any(|r| matches!(r, HostSelectRow::Db { target: 1, .. })));
        app.host_select_tag_filter = None;
        app.host_select_for_panel = Some(crate::file_panels::Side::Right);
        assert!(!app
            .host_select_rows()
            .iter()
            .any(|r| matches!(r, HostSelectRow::Db { .. } | HostSelectRow::DbHeader { .. })));
    }

    #[test]
    fn selecting_a_db_target_queues_the_connect_and_folds_its_tags() {
        let mut app = app_with_db();
        app.tag_policies = vec![filar_core::TagPolicy {
            tag: "prod".into(),
            confirm_mode: filar_core::CommandConfirmMode::Always,
        }];
        app.sessions[0].confirm_mode = filar_core::CommandConfirmMode::Never;
        app.confirm_mode = filar_core::CommandConfirmMode::Never;
        app.connect_db_by_name("shop-db");
        assert_eq!(app.ctrl_o_selection, Some(app.db_selection_base()));
        assert!(app.ctrl_o_needs_connect, "the runner opens the connection");
        assert_eq!(app.target_name, "~shop-db");
        assert_eq!(app.confirm_mode, filar_core::CommandConfirmMode::Always);
        assert!(app.db.is_none(), "a database tab only once the swap lands");
    }

    #[test]
    fn tab_cycles_through_database_tags() {
        let mut app = app_with_db();
        app.db_targets[1].tags = vec!["db-only".into()];
        assert!(app.host_select_tags().iter().any(|t| t == "db-only"));
    }

    #[test]
    fn unknown_db_name_changes_nothing() {
        let mut app = app_with_db();
        app.connect_db_by_name("nope");
        assert!(!app.ctrl_o_needs_connect);
        assert!(app.ctrl_o_selection.is_none());
    }

    #[test]
    fn connected_tab_reports_tags_and_refuses_terminal_and_panels() {
        let mut app = app_with_db();
        connected(&mut app, 0);
        assert_eq!(app.active_ssh_tags(), vec!["db".to_string(), "prod".to_string()]);
        app.handle_key(ctrl('t'));
        assert!(!app.toggle_interactive);
        assert_eq!(last_system(&app), DB_TERMINAL_REFUSAL);
        app.handle_key(ctrl('g'));
        assert_eq!(last_system(&app), DB_PANELS_REFUSAL);
        assert!(app.file_panels.is_none());
    }

    #[test]
    fn a_db_tab_exports_into_its_target_folder() {
        let mut app = app_with_db();
        connected(&mut app, 0);
        assert_eq!(app.session_export_dir(app.active), "shop-db");
    }

    fn saved(db: Option<&str>) -> filar_core::Session {
        filar_core::Session {
            id: "1".into(),
            timestamp: "t".into(),
            target: "shop-db".into(),
            db: db.map(Into::into),
            ..serde_json::from_str(r#"{"id":"1","timestamp":"t","target":"t","messages":[]}"#)
                .unwrap()
        }
    }

    #[test]
    fn restored_db_session_reconnects_by_name_or_falls_back_to_local() {
        let mut app = app_with_db();
        app.apply_loaded_session(saved(Some("legacy")));
        assert_eq!(app.ctrl_o_selection, Some(app.db_selection_base() + 1));
        assert!(app.ctrl_o_needs_connect);

        let mut app = app_with_db();
        connected(&mut app, 0);
        app.apply_loaded_session(saved(Some("gone")));
        assert_eq!(app.ctrl_o_selection, Some(0), "back to local");
        assert!(app
            .messages
            .iter()
            .any(|b| matches!(b, ChatBlock::Error(e) if e.contains("'gone'"))));
    }

    #[test]
    fn moving_to_a_cluster_releases_the_database_connection() {
        let mut app = app_with_db();
        connected(&mut app, 0);
        let sid = app.sessions[app.active].id;
        let cluster = filar_core::KubeCluster {
            name: "prod-eu".into(),
            context: "ctx".into(),
            namespaces: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        app.activate_kube_target(cluster);
        assert!(app.db.is_none());
        assert_eq!(app.take_pending_net_releases(), [sid]);
    }

    fn propose(app: &mut App, pid: u64, command: &str) {
        let sid = app.sessions[app.active].id;
        app.handle_agent_event(crate::event::TuiEvent::Agent {
            session_id: sid,
            event: filar_agent::AgentEvent::CommandProposed {
                proposal_id: pid,
                command: command.into(),
                explanation: "remove stale users".into(),
                destructive: true,
                tool: filar_core::ToolInvocation {
                    name: "run_command".into(),
                    arguments: serde_json::json!({ "command": command }),
                },
                confirm_mode: filar_core::CommandConfirmMode::Always,
            },
        });
    }

    fn classified(app: &mut App, pid: u64) {
        let sid = app.sessions[app.active].id;
        app.handle_agent_event(crate::event::TuiEvent::Agent {
            session_id: sid,
            event: filar_agent::AgentEvent::SqlClassified {
                proposal_id: pid,
                class: filar_agent::SqlClass::Destructive,
                trace: "SQL-гейт: деструктив (DELETE без WHERE)".into(),
            },
        });
    }

    fn confirm(app: &mut App, command: &str) {
        let sid = app.sessions[app.active].id;
        let (respond_to, _rx) = tokio::sync::oneshot::channel();
        app.handle_agent_event(crate::event::TuiEvent::ConfirmationRequest {
            session_id: sid,
            command: command.into(),
            explanation: "remove stale users".into(),
            destructive: true,
            respond_to,
        });
    }

    #[test]
    fn a_gate_trace_is_kept_for_the_confirmation_window() {
        let mut app = app_with_db();
        connected(&mut app, 0);
        propose(&mut app, 7, "DELETE FROM users");
        classified(&mut app, 7);
        assert_eq!(
            app.sessions[app.active].sql_gate_trace,
            Some((7, "SQL-гейт: деструктив (DELETE без WHERE)".to_string()))
        );
        assert!(last_system(&app).starts_with("SQL-гейт"));

        // The confirmation window repeats it next to the SQL, once.
        confirm(&mut app, "DELETE FROM users");
        let pending = app.pending_confirm.as_ref().expect("a confirmation window");
        assert_eq!(pending.command, "DELETE FROM users");
        assert!(pending.destructive);
        assert_eq!(
            pending.explanation,
            "remove stale users\n\nSQL-гейт: деструктив (DELETE без WHERE)"
        );
        assert!(app.sessions[app.active].sql_gate_trace.is_none(), "used once");

        // The Ctrl+S export carries the trace from the feed.
        let md = crate::app::messages_to_markdown(&app.messages, &app.target_name, &None);
        assert!(md.contains("SQL-гейт: деструктив (DELETE без WHERE)"), "{md}");
    }

    #[test]
    fn a_trace_never_reaches_the_window_of_another_proposal() {
        let mut app = app_with_db();
        connected(&mut app, 0);
        // An auto-approved read left its trace; a later proposal has none.
        classified(&mut app, 7);
        propose(&mut app, 8, "DELETE FROM users");
        confirm(&mut app, "DELETE FROM users");
        let pending = app.pending_confirm.as_ref().expect("a confirmation window");
        assert_eq!(pending.explanation, "remove stale users");
    }
}
