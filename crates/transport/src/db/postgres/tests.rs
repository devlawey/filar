//! `PostgresExecutor` against a scripted PostgreSQL server speaking the wire
//! protocol over in-memory streams.
//!
//! The fake server answers the small set of messages tokio-postgres sends:
//! startup with cleartext password auth, simple query, Parse/Describe/Sync
//! (prepare), Close, and the cancel request on a separate stream. Its
//! "database" knows a few queries:
//!
//! - `SELECT * FROM t LIMIT n` — `n` rows of `(id, name)`;
//! - `INSERT …` — refused with SQLSTATE 25006 inside a read-only
//!   transaction, as PostgreSQL does;
//! - `SELECT pg_sleep(60)` — waits until a cancel request arrives, then fails
//!   with 57014;
//! - `SELECT notice()` — a NOTICE and one row;
//! - `SELECT boom` — fails with 42703;
//! - anything with a `;` in the middle — refused by Parse, as PostgreSQL
//!   refuses to prepare several statements.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;

use filar_core::{CoreError, Result, SecretProvider};

use super::*;
use crate::db::DbStreamOpener;
use crate::tunnel::SshTunnel;

const PASSWORD: &str = "s3cret-pg-pass";
const PID: i32 = 4242;
const KEY: i32 = 777;

#[derive(Default)]
struct FakeState {
    /// Every simple query and Parse text, in order.
    log: StdMutex<Vec<String>>,
    /// Cancel requests received.
    cancels: StdMutex<u32>,
    cancelled: Notify,
    /// Streams opened (connections + cancel requests).
    opened: StdMutex<u32>,
}

struct FakeOpener(Arc<FakeState>);

#[async_trait::async_trait]
impl DbStreamOpener for FakeOpener {
    async fn open(&self) -> Result<SshTunnel> {
        *lock(&self.0.opened) += 1;
        let (client, server) = duplex(64 * 1024);
        tokio::spawn(serve(server, Arc::clone(&self.0)));
        Ok(SshTunnel::from_io(client, "db", 5432))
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
        "PG_PASSWORD".to_string(),
        password.to_string(),
    )])))
}

fn options() -> PostgresOptions {
    let mut opts = PostgresOptions::new("db", "app", "reader");
    opts.password_secret = Some("PG_PASSWORD".into());
    opts.tls = DbTlsMode::Disable;
    opts
}

async fn connect_with(opts: PostgresOptions) -> (PostgresExecutor, Arc<FakeState>) {
    let state = Arc::new(FakeState::default());
    let exec = PostgresExecutor::connect(
        opts,
        Arc::new(FakeOpener(Arc::clone(&state))),
        secrets(PASSWORD),
    )
    .await
    .unwrap();
    (exec, state)
}

// ── fake server ────────────────────────────────────────────────────────

fn msg(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn cstr(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

fn ready(status: u8) -> Vec<u8> {
    msg(b'Z', &[status])
}

fn complete(tag: &str) -> Vec<u8> {
    msg(b'C', &cstr(tag))
}

fn error_fields(tag: u8, severity: &str, code: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in [(b'S', severity), (b'V', severity), (b'C', code), (b'M', message)] {
        body.push(field);
        body.extend(cstr(value));
    }
    body.push(0);
    msg(tag, &body)
}

fn row_description(names: &[&str]) -> Vec<u8> {
    let mut body = (names.len() as i16).to_be_bytes().to_vec();
    for name in names {
        body.extend(cstr(name));
        body.extend(0i32.to_be_bytes()); // table oid
        body.extend(0i16.to_be_bytes()); // column number
        body.extend(25i32.to_be_bytes()); // text
        body.extend((-1i16).to_be_bytes());
        body.extend((-1i32).to_be_bytes());
        body.extend(0i16.to_be_bytes()); // text format
    }
    msg(b'T', &body)
}

fn data_row(cells: &[Option<&str>]) -> Vec<u8> {
    let mut body = (cells.len() as i16).to_be_bytes().to_vec();
    for cell in cells {
        match cell {
            Some(v) => {
                body.extend((v.len() as i32).to_be_bytes());
                body.extend(v.as_bytes());
            }
            None => body.extend((-1i32).to_be_bytes()),
        }
    }
    msg(b'D', &body)
}

async fn read_i32(s: &mut DuplexStream) -> Option<i32> {
    let mut b = [0u8; 4];
    s.read_exact(&mut b).await.ok()?;
    Some(i32::from_be_bytes(b))
}

async fn read_message(s: &mut DuplexStream) -> Option<(u8, Vec<u8>)> {
    let mut tag = [0u8; 1];
    s.read_exact(&mut tag).await.ok()?;
    let len = read_i32(s).await? as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    s.read_exact(&mut body).await.ok()?;
    Some((tag[0], body))
}

fn first_cstr(body: &[u8]) -> String {
    let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
    String::from_utf8_lossy(&body[..end]).into_owned()
}

async fn serve(mut s: DuplexStream, state: Arc<FakeState>) {
    // Startup or cancel request: length, code, payload.
    let Some(len) = read_i32(&mut s).await else { return };
    let mut rest = vec![0u8; (len as usize).saturating_sub(4)];
    if s.read_exact(&mut rest).await.is_err() {
        return;
    }
    let code = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
    if code == 80_877_102 {
        let pid = i32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
        let key = i32::from_be_bytes([rest[8], rest[9], rest[10], rest[11]]);
        if pid == PID && key == KEY {
            *lock(&state.cancels) += 1;
            state.cancelled.notify_waiters();
        }
        return;
    }

    // Cleartext password auth.
    let _ = s.write_all(&msg(b'R', &3i32.to_be_bytes())).await;
    let Some((b'p', body)) = read_message(&mut s).await else { return };
    if first_cstr(&body) != PASSWORD {
        let _ = s
            .write_all(&error_fields(
                b'E',
                "FATAL",
                "28P01",
                "password authentication failed for user \"reader\"",
            ))
            .await;
        return;
    }
    let mut out = msg(b'R', &0i32.to_be_bytes());
    out.extend(msg(b'S', &[cstr("server_version"), cstr("16.0")].concat()));
    let mut key = PID.to_be_bytes().to_vec();
    key.extend(KEY.to_be_bytes());
    out.extend(msg(b'K', &key));
    out.extend(ready(b'I'));
    let _ = s.write_all(&out).await;

    let mut read_only_tx = false;
    let mut in_tx = false;
    let mut skip_to_sync = false;
    while let Some((tag, body)) = read_message(&mut s).await {
        let status = |in_tx: bool| if in_tx { b'T' } else { b'I' };
        match tag {
            b'X' => return,
            b'P' => {
                // Parse: statement name, then query text.
                let name_end = body.iter().position(|&b| b == 0).unwrap_or(0);
                let query = first_cstr(&body[name_end + 1..]);
                lock(&state.log).push(format!("PARSE {query}"));
                let trimmed = query.trim().trim_end_matches(';');
                if trimmed.contains(';') {
                    skip_to_sync = true;
                    let _ = s
                        .write_all(&error_fields(
                            b'E',
                            "ERROR",
                            "42601",
                            "cannot insert multiple commands into a prepared statement",
                        ))
                        .await;
                } else {
                    let _ = s.write_all(&msg(b'1', &[])).await;
                }
            }
            b'D' if !skip_to_sync => {
                let mut out = msg(b't', &0i16.to_be_bytes());
                out.extend(msg(b'n', &[]));
                let _ = s.write_all(&out).await;
            }
            b'C' if !skip_to_sync => {
                let _ = s.write_all(&msg(b'3', &[])).await;
            }
            b'S' => {
                skip_to_sync = false;
                let _ = s.write_all(&ready(status(in_tx))).await;
            }
            b'H' | b'D' | b'C' => {}
            b'Q' => {
                let query = first_cstr(&body);
                lock(&state.log).push(query.clone());
                let mut out = Vec::new();
                for statement in query.split(';').map(str::trim).filter(|q| !q.is_empty()) {
                    if statement == "BEGIN TRANSACTION READ ONLY" {
                        in_tx = true;
                        read_only_tx = true;
                        out.extend(complete("BEGIN"));
                    } else if statement == "ROLLBACK" {
                        in_tx = false;
                        read_only_tx = false;
                        out.extend(complete("ROLLBACK"));
                    } else if statement.starts_with("SET ") {
                        out.extend(complete("SET"));
                    } else if let Some(n) = statement.strip_prefix("SELECT * FROM t LIMIT ") {
                        let n: usize = n.parse().unwrap_or(0);
                        out.extend(row_description(&["id", "name"]));
                        for i in 0..n {
                            let id = i.to_string();
                            out.extend(data_row(&[Some(&id), if i % 2 == 0 { Some("row") } else { None }]));
                        }
                        out.extend(complete(&format!("SELECT {n}")));
                    } else if statement.starts_with("INSERT") {
                        if read_only_tx {
                            out.extend(error_fields(
                                b'E',
                                "ERROR",
                                "25006",
                                "cannot execute INSERT in a read-only transaction",
                            ));
                            let _ = s.write_all(&out).await;
                            let _ = s.write_all(&ready(b'E')).await;
                            out = Vec::new();
                            break;
                        }
                        out.extend(complete("INSERT 0 1"));
                    } else if statement == "SELECT pg_sleep(60)" {
                        let _ = s.write_all(&out).await;
                        out = Vec::new();
                        let cancelled = state.cancelled.notified();
                        let _ = tokio::time::timeout(Duration::from_secs(10), cancelled).await;
                        out.extend(error_fields(
                            b'E',
                            "ERROR",
                            "57014",
                            "canceling statement due to user request",
                        ));
                        let _ = s.write_all(&out).await;
                        let _ = s.write_all(&ready(if in_tx { b'E' } else { b'I' })).await;
                        out = Vec::new();
                        break;
                    } else if statement == "SELECT notice()" {
                        out.extend(error_fields(b'N', "NOTICE", "00000", "hello from the server"));
                        out.extend(row_description(&["notice"]));
                        out.extend(data_row(&[Some("ok")]));
                        out.extend(complete("SELECT 1"));
                    } else {
                        out.extend(error_fields(
                            b'E',
                            "ERROR",
                            "42703",
                            "column \"boom\" does not exist",
                        ));
                        let _ = s.write_all(&out).await;
                        let _ = s.write_all(&ready(if in_tx { b'E' } else { b'I' })).await;
                        out = Vec::new();
                        break;
                    }
                }
                if !out.is_empty() {
                    out.extend(ready(status(in_tx)));
                    let _ = s.write_all(&out).await;
                }
            }
            _ => {}
        }
    }
}

// ── tests ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn select_returns_a_table_and_sets_up_the_session() {
    let (exec, state) = connect_with(options()).await;
    let r = exec.run("SELECT * FROM t LIMIT 2").await.unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert_eq!(r.stdout, " id | name\n----+------\n 0  | row\n 1  | NULL\n(2 rows)\n");
    assert!(r.stderr.is_empty());
    let log = lock(&state.log).clone();
    assert!(log[0].contains("SET statement_timeout = 30000"), "{log:?}");
    assert!(log[0].contains("default_transaction_read_only = on"), "{log:?}");
    // One read-only transaction per query, rolled back.
    let begin = log.iter().position(|q| q == "BEGIN TRANSACTION READ ONLY").unwrap();
    assert_eq!(log[begin + 1], "PARSE SELECT * FROM t LIMIT 2");
    assert_eq!(log[begin + 2], "SELECT * FROM t LIMIT 2");
    assert_eq!(log[begin + 3], "ROLLBACK");
}

#[tokio::test]
async fn read_only_transaction_refuses_a_write() {
    let (exec, _state) = connect_with(options()).await;
    let r = exec.run("INSERT INTO t VALUES (1)").await.unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("25006"), "{}", r.stderr);
    assert!(r.stderr.contains("read-only transaction"), "{}", r.stderr);
    // The session is usable afterwards.
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(next.exit_code, Some(0), "{next:?}");
}

#[tokio::test]
async fn several_statements_are_refused_in_read_only_mode() {
    let (exec, state) = connect_with(options()).await;
    let r = exec
        .run("COMMIT; INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("42601"), "{}", r.stderr);
    let log = lock(&state.log).clone();
    assert!(
        !log.iter().any(|q| q == "COMMIT; INSERT INTO t VALUES (1)"),
        "the query must never run as a simple query: {log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("ROLLBACK"));
}

#[tokio::test]
async fn write_mode_runs_without_a_read_only_transaction() {
    let mut opts = options();
    opts.read_only = false;
    let (exec, state) = connect_with(opts).await;
    let r = exec.run("INSERT INTO t VALUES (1)").await.unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert!(r.stdout.contains("OK (1 rows affected)"), "{}", r.stdout);
    let log = lock(&state.log).clone();
    assert!(!log.iter().any(|q| q.contains("READ ONLY")), "{log:?}");
    assert!(!log[0].contains("default_transaction_read_only"), "{log:?}");
}

#[tokio::test]
async fn row_limit_truncates_and_cancels_the_rest() {
    let mut opts = options();
    opts.limits.max_rows = 100;
    let (exec, state) = connect_with(opts).await;
    let r = exec.run("SELECT * FROM t LIMIT 5000").await.unwrap();
    assert_eq!(r.exit_code, Some(0));
    assert!(r.stdout.contains("(100 rows)"), "{}", &r.stdout[r.stdout.len() - 200..]);
    assert!(r.stdout.contains("output truncated"));
    wait_for_cancels(&state, 1).await; // the rest of the result is cancelled
    // The connection is still in step.
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert!(next.stdout.contains("(1 row)"), "{}", next.stdout);
}

#[tokio::test]
async fn byte_limit_truncates() {
    let mut opts = options();
    opts.limits.max_bytes = 50;
    let (exec, _state) = connect_with(opts).await;
    let r = exec.run("SELECT * FROM t LIMIT 100").await.unwrap();
    assert!(r.stdout.contains("output truncated"), "{}", r.stdout);
    assert!(!r.stdout.contains("(100 rows)"));
}

#[tokio::test]
async fn cancel_stops_a_running_query() {
    let (exec, state) = connect_with(options()).await;
    let exec = Arc::new(exec);
    let running = tokio::spawn({
        let exec = Arc::clone(&exec);
        async move { exec.run("SELECT pg_sleep(60)").await }
    });
    // Wait until the query is on the wire.
    for _ in 0..200 {
        if lock(&state.log).iter().any(|q| q == "SELECT pg_sleep(60)") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    exec.cancel().await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the query did not stop after cancel")
        .unwrap()
        .unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("57014"), "{}", r.stderr);
    wait_for_cancels(&state, 1).await;
}

#[tokio::test]
async fn write_mode_batch_past_the_limit_is_read_to_its_end() {
    let mut opts = options();
    opts.read_only = false;
    opts.limits.max_rows = 10;
    let (exec, state) = connect_with(opts).await;
    let r = exec
        .run("INSERT INTO t VALUES (1); SELECT * FROM t LIMIT 50")
        .await
        .unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert!(r.stdout.contains("OK (1 rows affected)"), "{}", r.stdout);
    assert!(r.stdout.contains("(10 rows)"), "{}", r.stdout);
    assert!(r.stdout.contains("output truncated"), "{}", r.stdout);
    assert_eq!(*lock(&state.cancels), 0, "a write batch is never cut short");
}

#[tokio::test]
async fn result_sets_after_the_limit_are_marked_truncated() {
    let mut opts = options();
    opts.read_only = false;
    opts.limits.max_rows = 3;
    let (exec, _state) = connect_with(opts).await;
    let r = exec
        .run("SELECT * FROM t LIMIT 5; SELECT * FROM t LIMIT 2")
        .await
        .unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert_eq!(r.stdout.matches("output truncated").count(), 2, "{}", r.stdout);
}

#[tokio::test]
async fn a_cancelled_connection_is_not_reused() {
    let (exec, state) = connect_with(options()).await;
    let exec = Arc::new(exec);
    let running = tokio::spawn({
        let exec = Arc::clone(&exec);
        async move { exec.run("SELECT pg_sleep(60)").await }
    });
    wait_for_query(&state, "SELECT pg_sleep(60)").await;
    exec.cancel().await.unwrap();
    running.await.unwrap().unwrap();
    let opened_before = *lock(&state.opened);
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(next.exit_code, Some(0));
    assert_eq!(
        *lock(&state.opened),
        opened_before + 1,
        "a late cancel must not reach the next query: new connection"
    );
}

#[tokio::test]
async fn idle_cancel_keeps_the_connection() {
    let (exec, state) = connect_with(options()).await;
    exec.cancel().await.unwrap();
    exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(*lock(&state.opened), 1);
}

#[tokio::test]
async fn a_dropped_run_leaves_the_connection_unusable() {
    let (exec, state) = connect_with(options()).await;
    let exec = Arc::new(exec);
    let running = tokio::spawn({
        let exec = Arc::clone(&exec);
        async move { exec.run("SELECT pg_sleep(60)").await }
    });
    wait_for_query(&state, "SELECT pg_sleep(60)").await;
    running.abort();
    let _ = running.await;
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(next.exit_code, Some(0), "{next:?}");
    assert_eq!(*lock(&state.opened), 2, "reconnected instead of reusing");
}

#[tokio::test]
async fn query_past_its_time_budget_is_cancelled_and_reported() {
    let mut opts = options();
    opts.limits.statement_timeout = Duration::from_millis(100);
    let (exec, state) = connect_with(opts).await;
    let err = exec.run("SELECT pg_sleep(60)").await.unwrap_err().to_string();
    assert!(err.contains("did not finish"), "{err}");
    assert!(err.contains("cancel request was sent"), "{err}");
    wait_for_cancels(&state, 1).await;
    let next = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(next.exit_code, Some(0));
}

/// The fake server counts a cancel request on its own task: wait for it.
async fn wait_for_cancels(state: &FakeState, n: u32) {
    for _ in 0..200 {
        if *lock(&state.cancels) >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*lock(&state.cancels), n);
}

async fn wait_for_query(state: &FakeState, query: &str) {
    for _ in 0..200 {
        if lock(&state.log).iter().any(|q| q == query) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{query} never reached the server");
}

#[tokio::test]
async fn cancel_without_a_query_is_a_no_op() {
    let (exec, state) = connect_with(options()).await;
    exec.cancel().await.unwrap();
    assert_eq!(*lock(&state.cancels), 0);
}

#[tokio::test]
async fn server_error_and_notice_go_to_stderr() {
    let (exec, _state) = connect_with(options()).await;
    let r = exec.run("SELECT boom").await.unwrap();
    assert_eq!(r.exit_code, Some(1));
    assert!(r.stderr.contains("ERROR 42703: column \"boom\" does not exist"), "{}", r.stderr);

    let r = exec.run("SELECT notice()").await.unwrap();
    assert_eq!(r.exit_code, Some(0));
    assert!(r.stderr.contains("NOTICE: hello from the server"), "{}", r.stderr);
    assert!(r.stdout.contains("ok"), "{}", r.stdout);
}

#[tokio::test]
async fn wrong_password_error_never_contains_the_secret() {
    let state = Arc::new(FakeState::default());
    let wrong = "not-the-password-xyz";
    let err = PostgresExecutor::connect(options(), Arc::new(FakeOpener(state)), secrets(wrong))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("28P01"), "{err}");
    assert!(!err.contains(wrong), "{err}");
    assert!(!err.contains(PASSWORD), "{err}");
}

#[tokio::test]
async fn missing_password_secret_is_a_secret_error() {
    let state = Arc::new(FakeState::default());
    let empty: Arc<dyn SecretProvider> = Arc::new(Secrets(HashMap::new()));
    let err = PostgresExecutor::connect(options(), Arc::new(FakeOpener(state)), empty)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Secret(_)), "{err:?}");
}

#[tokio::test]
async fn closed_connection_reconnects_before_the_next_query() {
    let (exec, state) = connect_with(options()).await;
    exec.close().await;
    let r = exec.run("SELECT * FROM t LIMIT 1").await.unwrap();
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(*lock(&state.opened), 2, "one reconnect");
}

#[tokio::test]
async fn debug_does_not_show_secrets() {
    let (exec, _state) = connect_with(options()).await;
    let text = format!("{exec:?}");
    assert!(!text.contains(PASSWORD), "{text}");
    assert!(text.contains("reader"), "{text}");
}

/// Integration test against a real PostgreSQL behind docker-sshd.
///
/// Needs docker-sshd on `127.0.0.1:2222` (`SSH_PASSWORD`) and a PostgreSQL
/// reachable from inside it at `FILAR_TEST_PG_HOST` (port 5432, database and
/// user `postgres`, password in `FILAR_TEST_PG_PASSWORD`, TLS off).
#[tokio::test]
#[ignore = "requires Docker sshd on port 2222 and a PostgreSQL reachable from it"]
async fn real_postgres_over_an_ssh_tunnel_is_read_only() {
    use filar_core::{EnvSecretProvider, HostKeyPolicy, SshAuth, SshTarget};
    let pg_host = std::env::var("FILAR_TEST_PG_HOST").expect("set FILAR_TEST_PG_HOST");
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
        &pg_host,
        5432,
        crate::tunnel::DEFAULT_TUNNEL_OPEN_TIMEOUT,
    );
    let mut opts = PostgresOptions::new(&pg_host, "postgres", "postgres");
    opts.password_secret = Some("FILAR_TEST_PG_PASSWORD".into());
    opts.tls = DbTlsMode::Disable;
    let pg = PostgresExecutor::connect(opts, Arc::new(opener), Arc::new(EnvSecretProvider::new()))
        .await
        .unwrap();
    let r = pg.run("SELECT 1 AS one").await.unwrap();
    assert!(r.stdout.contains("(1 row)"), "{r:?}");
    let w = pg.run("CREATE TABLE filar_should_not_exist (id int)").await.unwrap();
    assert_eq!(w.exit_code, Some(1), "{w:?}");
    assert!(w.stderr.contains("25006"), "{}", w.stderr);
    ssh.close().await.unwrap();
}
