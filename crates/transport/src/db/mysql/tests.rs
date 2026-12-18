//! `MysqlExecutor` against a scripted MySQL server speaking the client/server
//! protocol over in-memory streams (through the real `127.0.0.1` bridge).
//!
//! The fake server does `mysql_native_password` auth (checking the scramble),
//! COM_QUERY with text result sets and multi-statements, COM_STMT_PREPARE /
//! COM_STMT_CLOSE and COM_QUIT. Its "database" knows:
//!
//! - `SELECT VERSION()` — `8.0.36-fake` (or a MariaDB version);
//! - `SELECT * FROM t LIMIT n` — `n` rows of `(id, name)`;
//! - `INSERT …` — refused with 1792 inside a read-only transaction;
//! - `SELECT SLEEP(60)` — waits for `KILL QUERY <id>` from a second
//!   connection, then fails with 1317;
//! - `SELECT boom` — fails with 1054;
//! - Prepare refuses several statements (1064) and `LOCK …` (1295).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Duration;

use sha1::{Digest, Sha1};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;

use filar_core::{CoreError, Result, SecretProvider};

use super::*;
use crate::db::DbStreamOpener;
use crate::tunnel::SshTunnel;

const PASSWORD: &str = "s3cret-my-pass";
const SCRAMBLE: [u8; 20] = *b"abcdefghijklmnopqrst";

#[derive(Default)]
struct FakeState {
    log: StdMutex<Vec<String>>,
    kills: StdMutex<u32>,
    killed: Notify,
    opened: StdMutex<u32>,
    next_id: AtomicU32,
    mariadb: bool,
}

struct FakeOpener(Arc<FakeState>);

#[async_trait::async_trait]
impl DbStreamOpener for FakeOpener {
    async fn open(&self) -> Result<SshTunnel> {
        *lock(&self.0.opened) += 1;
        let (client, server) = duplex(64 * 1024);
        tokio::spawn(serve(server, Arc::clone(&self.0)));
        Ok(SshTunnel::from_io(client, "db", 3306))
    }
}

struct Secrets(HashMap<String, String>);

impl SecretProvider for Secrets {
    fn get(&self, name: &str) -> Result<String> {
        self.0
            .get(name)
            .cloned()
            .ok_or_else(|| CoreError::Secret(name.to_string()))
    }
    fn secret_names(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
}

fn secrets(password: &str) -> Arc<dyn SecretProvider> {
    Arc::new(Secrets(HashMap::from([(
        "MY_PASSWORD".to_string(),
        password.to_string(),
    )])))
}

fn options() -> MysqlOptions {
    let mut opts = MysqlOptions::new("db", Some("app"), "reader");
    opts.password_secret = Some("MY_PASSWORD".into());
    opts.tls = DbTlsMode::Disable;
    opts
}

async fn connect_with(opts: MysqlOptions, state: FakeState) -> (MysqlExecutor, Arc<FakeState>) {
    let state = Arc::new(state);
    let exec = MysqlExecutor::connect(
        opts,
        Arc::new(FakeOpener(Arc::clone(&state))),
        secrets(PASSWORD),
    )
    .await
    .unwrap();
    (exec, state)
}

async fn connect(opts: MysqlOptions) -> (MysqlExecutor, Arc<FakeState>) {
    connect_with(opts, FakeState::default()).await
}

// ── fake server ────────────────────────────────────────────────────────

const CAPS: u32 = 0x0000_0001 // LONG_PASSWORD
    | 0x0000_0008 // CONNECT_WITH_DB
    | 0x0000_0200 // PROTOCOL_41
    | 0x0000_2000 // TRANSACTIONS
    | 0x0000_8000 // SECURE_CONNECTION
    | 0x0001_0000 // MULTI_STATEMENTS
    | 0x0002_0000 // MULTI_RESULTS
    | 0x0008_0000; // PLUGIN_AUTH

const ST_IN_TRANS: u16 = 0x0001;
const ST_AUTOCOMMIT: u16 = 0x0002;
const ST_MORE_RESULTS: u16 = 0x0008;

struct Wire {
    s: DuplexStream,
    seq: u8,
}

impl Wire {
    async fn read(&mut self) -> Option<Vec<u8>> {
        let mut head = [0u8; 4];
        self.s.read_exact(&mut head).await.ok()?;
        let len = u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize;
        self.seq = head[3].wrapping_add(1);
        let mut body = vec![0u8; len];
        self.s.read_exact(&mut body).await.ok()?;
        Some(body)
    }

    async fn write(&mut self, payload: &[u8]) {
        let len = payload.len() as u32;
        let mut out = len.to_le_bytes()[..3].to_vec();
        out.push(self.seq);
        out.extend_from_slice(payload);
        self.seq = self.seq.wrapping_add(1);
        let _ = self.s.write_all(&out).await;
    }

    async fn ok(&mut self, affected: u8, status: u16) {
        let mut p = vec![0x00, affected, 0];
        p.extend(status.to_le_bytes());
        p.extend(0u16.to_le_bytes());
        self.write(&p).await;
    }

    async fn err(&mut self, code: u16, state: &str, message: &str) {
        let mut p = vec![0xff];
        p.extend(code.to_le_bytes());
        p.push(b'#');
        p.extend(state.as_bytes());
        p.extend(message.as_bytes());
        self.write(&p).await;
    }

    async fn eof(&mut self, status: u16) {
        let mut p = vec![0xfe];
        p.extend(0u16.to_le_bytes());
        p.extend(status.to_le_bytes());
        self.write(&p).await;
    }

    async fn result_set(&mut self, names: &[&str], rows: &[Vec<Option<String>>], status: u16) {
        self.write(&[names.len() as u8]).await;
        for name in names {
            let mut p = Vec::new();
            for part in ["def", "", "t", "t", name, name] {
                lenenc_str(&mut p, part.as_bytes());
            }
            p.push(0x0c);
            p.extend(33u16.to_le_bytes());
            p.extend(255u32.to_le_bytes());
            p.push(0xfd); // VAR_STRING
            p.extend(0u16.to_le_bytes());
            p.push(0);
            p.extend(0u16.to_le_bytes());
            self.write(&p).await;
        }
        self.eof(status).await;
        for row in rows {
            let mut p = Vec::new();
            for cell in row {
                match cell {
                    Some(v) => lenenc_str(&mut p, v.as_bytes()),
                    None => p.push(0xfb),
                }
            }
            self.write(&p).await;
        }
        self.eof(status).await;
    }
}

fn lenenc_str(p: &mut Vec<u8>, s: &[u8]) {
    assert!(s.len() < 251);
    p.push(s.len() as u8);
    p.extend_from_slice(s);
}

fn native_scramble(password: &str) -> Vec<u8> {
    let stage1 = Sha1::digest(password.as_bytes());
    let stage2 = Sha1::digest(stage1);
    let mut h = Sha1::new();
    h.update(SCRAMBLE);
    h.update(stage2);
    let mix = h.finalize();
    stage1.iter().zip(mix.iter()).map(|(a, b)| a ^ b).collect()
}

/// Auth data from a HandshakeResponse41 (after user name).
fn auth_response(body: &[u8]) -> Vec<u8> {
    let caps = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    let mut i = 4 + 4 + 1 + 23;
    while body[i] != 0 {
        i += 1;
    }
    i += 1;
    let len = body[i] as usize;
    let _ = caps; // 1-byte length works for both encodings below 251
    body[i + 1..i + 1 + len].to_vec()
}

async fn serve(s: DuplexStream, state: Arc<FakeState>) {
    let id = state.next_id.fetch_add(1, AtomicOrdering::SeqCst) + 1;
    let mut w = Wire { s, seq: 0 };
    let version = if state.mariadb { "5.5.5-10.11.6-MariaDB" } else { "8.0.36-fake" };
    let mut hello = vec![0x0a];
    hello.extend(version.as_bytes());
    hello.push(0);
    hello.extend(id.to_le_bytes());
    hello.extend(&SCRAMBLE[..8]);
    hello.push(0);
    hello.extend(((CAPS & 0xffff) as u16).to_le_bytes());
    hello.push(33);
    hello.extend(ST_AUTOCOMMIT.to_le_bytes());
    hello.extend(((CAPS >> 16) as u16).to_le_bytes());
    hello.push(21);
    hello.extend([0u8; 10]);
    hello.extend(&SCRAMBLE[8..]);
    hello.push(0);
    hello.extend(b"mysql_native_password\0");
    w.write(&hello).await;

    let Some(response) = w.read().await else { return };
    if auth_response(&response) != native_scramble(PASSWORD) {
        w.err(1045, "28000", "Access denied for user 'reader'@'localhost' (using password: YES)")
            .await;
        return;
    }
    w.ok(0, ST_AUTOCOMMIT).await;

    let mut read_only_tx = false;
    let mut in_tx = false;
    while let Some(packet) = {
        w.seq = 0;
        w.read().await
    } {
        let Some((&command, body)) = packet.split_first() else { return };
        let text = String::from_utf8_lossy(body).into_owned();
        match command {
            0x01 => return, // COM_QUIT
            0x19 => {}      // COM_STMT_CLOSE: no answer
            0x16 => {
                lock(&state.log).push(format!("PREPARE {text}"));
                let trimmed = text.trim().trim_end_matches(';');
                if trimmed.contains(';') {
                    w.err(1064, "42000", "You have an error in your SQL syntax").await;
                } else if trimmed.starts_with("LOCK") {
                    w.err(1295, "HY000", "This command is not supported in the prepared statement protocol yet").await;
                } else {
                    let mut p = vec![0x00];
                    p.extend(7u32.to_le_bytes());
                    p.extend(0u16.to_le_bytes());
                    p.extend(0u16.to_le_bytes());
                    p.push(0);
                    p.extend(0u16.to_le_bytes());
                    w.write(&p).await;
                }
            }
            0x03 => {
                lock(&state.log).push(text.clone());
                let statements: Vec<String> = text
                    .split(';')
                    .map(|q| q.trim().to_string())
                    .filter(|q| !q.is_empty())
                    .collect();
                let n = statements.len();
                for (k, q) in statements.iter().enumerate() {
                    let tx = if in_tx { ST_IN_TRANS } else { 0 };
                    let more = if k + 1 < n { ST_MORE_RESULTS } else { 0 };
                    if q == "START TRANSACTION READ ONLY" {
                        in_tx = true;
                        read_only_tx = true;
                        w.ok(0, ST_AUTOCOMMIT | ST_IN_TRANS | more).await;
                    } else if q == "ROLLBACK" {
                        in_tx = false;
                        read_only_tx = false;
                        w.ok(0, ST_AUTOCOMMIT | more).await;
                    } else if q.starts_with("SET ") {
                        w.ok(0, ST_AUTOCOMMIT | tx | more).await;
                    } else if q == "SELECT VERSION()" {
                        w.result_set(&["VERSION()"], &[vec![Some(version.to_string())]], ST_AUTOCOMMIT | tx | more)
                            .await;
                    } else if let Some(count) = q.strip_prefix("SELECT * FROM t LIMIT ") {
                        let count: usize = count.parse().unwrap_or(0);
                        let rows: Vec<Vec<Option<String>>> = (0..count)
                            .map(|i| vec![Some(i.to_string()), (i % 2 == 0).then(|| "row".to_string())])
                            .collect();
                        w.result_set(&["id", "name"], &rows, ST_AUTOCOMMIT | tx | more).await;
                    } else if q.starts_with("INSERT") {
                        if read_only_tx {
                            w.err(1792, "25006", "Cannot execute statement in a READ ONLY transaction.").await;
                            break;
                        }
                        w.ok(1, ST_AUTOCOMMIT | tx | more).await;
                    } else if let Some(target) = q.strip_prefix("KILL QUERY ") {
                        let _ = target;
                        *lock(&state.kills) += 1;
                        state.killed.notify_waiters();
                        w.ok(0, ST_AUTOCOMMIT | more).await;
                    } else if q == "SELECT SLEEP(60)" {
                        let killed = state.killed.notified();
                        let _ = tokio::time::timeout(Duration::from_secs(10), killed).await;
                        w.err(1317, "70100", "Query execution was interrupted").await;
                        break;
                    } else {
                        w.err(1054, "42S22", "Unknown column 'boom' in 'field list'").await;
                        break;
                    }
                }
            }
            _ => w.ok(0, ST_AUTOCOMMIT).await,
        }
    }
}

// ── tests ──────────────────────────────────────────────────────────────

async fn wait_for_query(state: &FakeState, query: &str) {
    for _ in 0..300 {
        if lock(&state.log).iter().any(|q| q == query) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{query} never reached the server");
}

async fn wait_for_kills(state: &FakeState, n: u32) {
    for _ in 0..300 {
        if *lock(&state.kills) >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*lock(&state.kills), n);
}

#[tokio::test]
async fn select_returns_a_table_and_sets_up_a_read_only_session() {
    let (exec, state) = connect(options()).await;
    let r = exec.run("SELECT * FROM t LIMIT 2").await.unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert_eq!(r.stdout, " id | name\n----+------\n 0  | row\n 1  | NULL\n(2 rows)\n");
    let log = lock(&state.log).clone();
    assert!(log.contains(&"SET SESSION max_execution_time = 30000".to_string()), "{log:?}");
    assert!(log.contains(&"SET SESSION TRANSACTION READ ONLY".to_string()), "{log:?}");
    let begin = log.iter().position(|q| q == "START TRANSACTION READ ONLY").unwrap();
    assert_eq!(log[begin + 1], "PREPARE SELECT * FROM t LIMIT 2");
    assert_eq!(log[begin + 2], "SELECT * FROM t LIMIT 2");
    assert_eq!(log[begin + 3], "ROLLBACK");
}

#[tokio::test]
async fn mariadb_gets_max_statement_time() {
    let state = FakeState {
        mariadb: true,
        ..FakeState::default()
    };
    let (_exec, state) = connect_with(options(), state).await;
    let log = lock(&state.log).clone();
    assert!(log.contains(&"SET SESSION max_statement_time = 30".to_string()), "{log:?}");
    assert!(!log.iter().any(|q| q.contains("max_execution_time")), "{log:?}");
}

#[tokio::test]
async fn read_only_transaction_refuses_a_write() {
    let (exec, _state) = connect(options()).await;
    let r = exec.run("INSERT INTO t VALUES (1)").await.unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("1792") && r.stderr.contains("25006"), "{}", r.stderr);
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(next.exit_code, Some(0), "{next:?}");
}

#[tokio::test]
async fn several_statements_are_refused_in_read_only_mode() {
    let (exec, state) = connect(options()).await;
    let r = exec.run("COMMIT; INSERT INTO t VALUES (1)").await.unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("1064"), "{}", r.stderr);
    let log = lock(&state.log).clone();
    assert!(!log.iter().any(|q| q == "COMMIT; INSERT INTO t VALUES (1)"), "{log:?}");
    assert_eq!(log.last().map(String::as_str), Some("ROLLBACK"));
}

#[tokio::test]
async fn unpreparable_statement_is_refused_with_a_hint() {
    let (exec, _state) = connect(options()).await;
    let r = exec.run("LOCK TABLES t READ").await.unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("1295") && r.stderr.contains("can prepare"), "{}", r.stderr);
}

#[tokio::test]
async fn write_mode_batch_past_the_limit_is_read_to_its_end() {
    let mut opts = options();
    opts.read_only = false;
    opts.limits.max_rows = 10;
    let (exec, state) = connect(opts).await;
    let r = exec
        .run("INSERT INTO t VALUES (1); SELECT * FROM t LIMIT 50; SELECT * FROM t LIMIT 2")
        .await
        .unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert!(r.stdout.contains("OK (1 rows affected)"), "{}", r.stdout);
    assert!(r.stdout.contains("(10 rows)"), "{}", r.stdout);
    assert_eq!(r.stdout.matches("output truncated").count(), 2, "{}", r.stdout);
    assert_eq!(*lock(&state.kills), 0);
    let log = lock(&state.log).clone();
    assert!(!log.iter().any(|q| q.contains("READ ONLY")), "{log:?}");
}

#[tokio::test]
async fn row_limit_truncates_and_kills_the_rest() {
    let mut opts = options();
    opts.limits.max_rows = 100;
    let (exec, state) = connect(opts).await;
    let r = exec.run("SELECT * FROM t LIMIT 2000").await.unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert!(r.stdout.contains("(100 rows)"));
    assert!(r.stdout.contains("output truncated"));
    wait_for_kills(&state, 1).await;
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert!(next.stdout.contains("(1 row)"), "{}", next.stdout);
}

#[tokio::test]
async fn byte_limit_truncates() {
    let mut opts = options();
    opts.limits.max_bytes = 50;
    let (exec, _state) = connect(opts).await;
    let r = exec.run("SELECT * FROM t LIMIT 100").await.unwrap();
    assert!(r.stdout.contains("output truncated"), "{}", r.stdout);
}

#[tokio::test]
async fn cancel_kills_a_running_query_and_retires_the_connection() {
    let (exec, state) = connect(options()).await;
    let exec = Arc::new(exec);
    let running = tokio::spawn({
        let exec = Arc::clone(&exec);
        async move { exec.run("SELECT SLEEP(60)").await }
    });
    wait_for_query(&state, "SELECT SLEEP(60)").await;
    exec.cancel().await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the query did not stop after cancel")
        .unwrap()
        .unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("1317"), "{}", r.stderr);
    wait_for_kills(&state, 1).await;
    assert!(lock(&state.log).iter().any(|q| q == "KILL QUERY 1"));
    let opened = *lock(&state.opened);
    exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(*lock(&state.opened), opened + 1, "a fresh connection after a cancel");
}

#[tokio::test]
async fn query_past_its_time_budget_is_killed_and_reported() {
    let mut opts = options();
    opts.limits.statement_timeout = Duration::from_millis(100);
    let (exec, state) = connect(opts).await;
    let err = exec.run("SELECT SLEEP(60)").await.unwrap_err().to_string();
    assert!(err.contains("did not finish"), "{err}");
    assert!(err.contains("KILL QUERY was sent"), "{err}");
    assert!(err.contains("may still have run"), "{err}");
    wait_for_kills(&state, 1).await;
    let opened = *lock(&state.opened);
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(next.exit_code, Some(0));
    assert_eq!(*lock(&state.opened), opened + 1, "reconnected after the timeout");
}

#[tokio::test]
async fn too_large_timeout_is_a_config_error() {
    let mut opts = options();
    opts.limits.statement_timeout = Duration::MAX;
    let state = Arc::new(FakeState::default());
    let err = MysqlExecutor::connect(opts, Arc::new(FakeOpener(state)), secrets(PASSWORD))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Config(_)), "{err:?}");
}

#[tokio::test]
async fn idle_cancel_is_a_no_op() {
    let (exec, state) = connect(options()).await;
    exec.cancel().await.unwrap();
    exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(*lock(&state.kills), 0);
    assert_eq!(*lock(&state.opened), 1);
}

#[tokio::test]
async fn server_error_goes_to_stderr() {
    let (exec, _state) = connect(options()).await;
    let r = exec.run("SELECT boom").await.unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("ERROR 1054 (42S22): Unknown column"), "{}", r.stderr);
}

#[tokio::test]
async fn wrong_password_error_never_contains_the_secret() {
    let state = Arc::new(FakeState::default());
    let wrong = "not-the-password-xyz";
    let err = MysqlExecutor::connect(options(), Arc::new(FakeOpener(state)), secrets(wrong))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("1045"), "{err}");
    assert!(!err.contains(wrong) && !err.contains(PASSWORD), "{err}");
}

#[tokio::test]
async fn missing_password_secret_is_a_secret_error() {
    let state = Arc::new(FakeState::default());
    let empty: Arc<dyn SecretProvider> = Arc::new(Secrets(HashMap::new()));
    let err = MysqlExecutor::connect(options(), Arc::new(FakeOpener(state)), empty)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Secret(_)), "{err:?}");
}

#[tokio::test]
async fn closed_connection_reconnects_before_the_next_query() {
    let (exec, state) = connect(options()).await;
    exec.close().await;
    let r = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(*lock(&state.opened), 2);
}

#[tokio::test]
async fn debug_does_not_show_secrets() {
    let (exec, _state) = connect(options()).await;
    let text = format!("{exec:?}");
    assert!(!text.contains(PASSWORD) && text.contains("reader"), "{text}");
}

/// Integration test against a real MySQL/MariaDB behind docker-sshd.
///
/// Needs docker-sshd on `127.0.0.1:2222` (`SSH_PASSWORD`) and a MySQL or
/// MariaDB reachable from inside it at `FILAR_TEST_MYSQL_HOST` (port 3306,
/// user `root`, password in `FILAR_TEST_MYSQL_PASSWORD`, TLS off) and a
/// disposable, existing schema named by `FILAR_TEST_MYSQL_SCHEMA` (the write
/// attempt targets it, never a system schema).
#[tokio::test]
#[ignore = "requires Docker sshd on port 2222 and a MySQL/MariaDB reachable from it"]
async fn real_mysql_over_an_ssh_tunnel_is_read_only() {
    use filar_core::{EnvSecretProvider, HostKeyPolicy, SshAuth, SshTarget};
    let host = std::env::var("FILAR_TEST_MYSQL_HOST").expect("set FILAR_TEST_MYSQL_HOST");
    let schema = std::env::var("FILAR_TEST_MYSQL_SCHEMA").expect("set FILAR_TEST_MYSQL_SCHEMA");
    let target = SshTarget {
        name: "test".into(),
        host: "127.0.0.1".into(),
        port: 2222,
        user: "testuser".into(),
        auth: SshAuth::Password { password: None },
        host_key_policy: HostKeyPolicy::Tofu,
        tags: Vec::new(),
    };
    let ssh = Arc::new(crate::SshExecutor::connect(&target).await.unwrap());
    let opener = crate::db::SshTunnelOpener::new(
        Arc::clone(&ssh),
        &host,
        3306,
        crate::tunnel::DEFAULT_TUNNEL_OPEN_TIMEOUT,
    );
    let mut opts = MysqlOptions::new(&host, Some(&schema), "root");
    opts.password_secret = Some("FILAR_TEST_MYSQL_PASSWORD".into());
    opts.tls = DbTlsMode::Disable;
    let db = MysqlExecutor::connect(opts, Arc::new(opener), Arc::new(EnvSecretProvider::new()))
        .await
        .unwrap();
    let r = db.run("SELECT 1 AS one").await.unwrap();
    assert!(r.stdout.contains("(1 row)"), "{r:?}");
    // `root` can write, so only the read-only transaction can refuse this.
    let w = db.run("CREATE TABLE filar_should_not_exist (id int)").await.unwrap();
    assert_eq!(w.exit_code, Some(1), "{w:?}");
    assert!(
        w.stderr.contains("1792") || w.stderr.contains("25006"),
        "refused for another reason: {}",
        w.stderr
    );
    ssh.close().await.unwrap();
}
