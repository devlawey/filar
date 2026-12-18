//! MySQL / MariaDB executor over an SSH tunnel (#721).
//!
//! [`MysqlExecutor`] is a [`CommandExecutor`] whose "command" is SQL. The
//! client is `mysql_async` in this process — no `mysql` CLI anywhere — and
//! the same security rules as the PostgreSQL executor (`db::postgres`) apply.
//!
//! # Transport: a one-shot local bridge
//!
//! `mysql_async` dials a TCP address itself and cannot be handed a stream,
//! so each connection goes through a one-shot `127.0.0.1` bridge
//! (`db::bridge`) to a fresh tunnel. TLS still verifies the certificate against the real
//! database host name ([`MysqlOptions::host`]), not `127.0.0.1`, and the
//! client never switches to the server's unix socket (`prefer_socket` off).
//!
//! # Read-only by default
//!
//! With [`MysqlOptions::read_only`] the session is `SET SESSION TRANSACTION
//! READ ONLY` and every query runs as exactly one statement inside its own
//! `START TRANSACTION READ ONLY` … `ROLLBACK`. One statement is enforced by
//! preparing the query first: the server refuses to prepare several, so a
//! query cannot `COMMIT` and write in a second statement. The server itself
//! rejects writes (error 1792, SQLSTATE 25006). A statement the server cannot
//! prepare at all (error 1295) is refused in read-only mode.
//!
//! # Limits, timeout and cancel
//!
//! - MySQL: `max_execution_time` (ms; SELECT only), MariaDB:
//!   `max_statement_time` (s) — chosen by `SELECT VERSION()`;
//! - the whole query has a client budget of the statement timeout + 5 s;
//!   past it the client tries `KILL QUERY` (best effort: the second
//!   connection may fail), drops the connection and returns `Err` — the
//!   statement may still have run;
//! - row and byte limits as for PostgreSQL: read-only stops reading, kills
//!   the rest and retires the connection (no `ROLLBACK` drain of a killed
//!   stream), write mode reads to the end and discards;
//! - [`CommandExecutor::cancel`] runs `KILL QUERY <id>` on a second
//!   connection; a connection that got one is retired after the query.
//!
//! # Secrets
//!
//! The password comes only from the [`SecretProvider`] under
//! [`MysqlOptions::password_secret`]; it is handed to `mysql_async` for the
//! handshake and never logged or put into an error.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use mysql_async::prelude::Queryable;
use mysql_async::{Conn, OptsBuilder, SslOpts, Value};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use filar_core::{CoreError, Result, SecretProvider};

use super::bridge::{open_bridge, Bridge};
use super::table::escape_cell;
use super::{render_table, DbLimits, DbStreamOpener, DbTlsMode};
use crate::{CommandExecutor, CommandResult};

/// Extra client time beyond the statement timeout for the whole query.
const CLIENT_TIMEOUT_GRACE: Duration = Duration::from_secs(5);
/// Bound on connecting: bridge, TLS, handshake, session setup.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on one `KILL QUERY` (its own connection included).
const CANCEL_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// MySQL error: this statement cannot be prepared.
const ER_UNSUPPORTED_PS: u16 = 1295;

/// How to reach and use one MySQL or MariaDB database.
#[derive(Debug, Clone)]
pub struct MysqlOptions {
    /// Database host name as the server certificate names it (also the
    /// tunnel target, as seen from the SSH host). Used for TLS verification.
    pub host: String,
    /// Default database (schema); `None` for none.
    pub database: Option<String>,
    /// Database user.
    pub user: String,
    /// Name of the password in the [`SecretProvider`]; `None` for an
    /// account without a password.
    pub password_secret: Option<String>,
    /// TLS policy; verify-full by default.
    pub tls: DbTlsMode,
    /// Read-only session and transactions (default `true`).
    pub read_only: bool,
    /// Row, byte and time limits.
    pub limits: DbLimits,
}

impl MysqlOptions {
    /// Options with the defaults: verify-full TLS, read-only, default limits.
    pub fn new(host: &str, database: Option<&str>, user: &str) -> Self {
        Self {
            host: host.to_string(),
            database: database.map(str::to_string),
            user: user.to_string(),
            password_secret: None,
            tls: DbTlsMode::default(),
            read_only: true,
            limits: DbLimits::default(),
        }
    }
}

/// An open connection with its bridge.
struct Connection {
    conn: Conn,
    /// Server-side id of this connection, the target of `KILL QUERY`.
    id: u32,
    /// Keeps the local bridge (and its tunnel) alive; dropping it cuts both.
    _bridge: Bridge,
    /// Cleared while a query runs; a `run` future dropped mid-query leaves
    /// the connection unusable and the next query reconnects.
    reusable: bool,
}

/// SQL executor for MySQL / MariaDB over a [`DbStreamOpener`].
pub struct MysqlExecutor {
    opts: MysqlOptions,
    opener: Arc<dyn DbStreamOpener>,
    secrets: Arc<dyn SecretProvider>,
    /// Serialises queries; holds the connection. `cancel()` never takes it.
    conn: Mutex<Option<Connection>>,
    /// Connection id of the query running right now, if any. `cancel()`
    /// reads it and marks [`cancel_sent`](Self::cancel_sent) under this one
    /// lock, so a cancel admitted for query A targets A's connection only.
    active: StdMutex<Option<u32>>,
    /// A `KILL QUERY` may have been sent for the current query (or its
    /// result was abandoned): retire the connection afterwards so a late
    /// kill cannot hit the next query.
    cancel_sent: AtomicBool,
    /// Client time budget of one query: statement timeout + grace.
    budget: Duration,
}

impl std::fmt::Debug for MysqlExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlExecutor")
            .field("host", &self.opts.host)
            .field("database", &self.opts.database)
            .field("user", &self.opts.user)
            .field("read_only", &self.opts.read_only)
            .finish_non_exhaustive()
    }
}

impl MysqlExecutor {
    /// Build the executor and connect once, so a wrong password, an
    /// unreachable server or a TLS failure shows up right away.
    pub async fn connect(
        opts: MysqlOptions,
        opener: Arc<dyn DbStreamOpener>,
        secrets: Arc<dyn SecretProvider>,
    ) -> Result<Self> {
        let budget = opts
            .limits
            .statement_timeout
            .checked_add(CLIENT_TIMEOUT_GRACE)
            .ok_or_else(|| CoreError::Config("database statement timeout is too large".into()))?;
        let exec = Self {
            opts,
            opener,
            secrets,
            conn: Mutex::new(None),
            active: StdMutex::new(None),
            cancel_sent: AtomicBool::new(false),
            budget,
        };
        {
            let first = exec.open_connection().await?;
            *exec.conn.lock().await = Some(first);
        }
        Ok(exec)
    }

    /// Options this executor was built with.
    pub fn options(&self) -> &MysqlOptions {
        &self.opts
    }

    /// Close the connection. The next query reconnects.
    pub async fn close(&self) {
        let taken = self.conn.lock().await.take();
        if let Some(c) = taken {
            let _ = tokio::time::timeout(Duration::from_secs(2), c.conn.disconnect()).await;
        }
    }

    async fn password(&self) -> Result<Option<Zeroizing<String>>> {
        let Some(name) = &self.opts.password_secret else {
            return Ok(None);
        };
        let secrets = Arc::clone(&self.secrets);
        let name = name.clone();
        // The provider may block (OS keyring): keep it off the runtime.
        let password = tokio::task::spawn_blocking(move || secrets.get(&name).map(Zeroizing::new))
            .await
            .map_err(|e| CoreError::Other(format!("secret lookup task failed: {e}")))??;
        Ok(Some(password))
    }

    /// Dial a bare authenticated connection through a fresh bridge.
    async fn dial(&self) -> Result<(Conn, Bridge)> {
        let password = self.password().await?;
        let bridge = open_bridge(&self.opener, STARTUP_TIMEOUT).await?;
        let addr = bridge.addr();
        let mut builder = OptsBuilder::default()
            .ip_or_hostname(addr.ip().to_string())
            .tcp_port(addr.port())
            .user(Some(self.opts.user.clone()))
            .pass(password.as_ref().map(|p| p.as_str().to_string()))
            .db_name(self.opts.database.clone())
            // Never "reconnect via the server's unix socket": that would
            // leave the tunnel.
            .prefer_socket(false)
            // Known values: no settings query at connect.
            .max_allowed_packet(Some(64 * 1024 * 1024))
            .wait_timeout(Some(28_800))
            .stmt_cache_size(0);
        if let DbTlsMode::VerifyFull { ca_file } = &self.opts.tls {
            let mut ssl = SslOpts::default()
                // The client dials 127.0.0.1; verify the database's own name.
                .with_danger_tls_hostname_override(Some(self.opts.host.clone()));
            if let Some(path) = ca_file {
                ssl = ssl.with_root_certs(vec![path.clone().into()]);
            }
            builder = builder.ssl_opts(Some(ssl));
        }
        let conn = Conn::new(builder)
            .await
            .map_err(|e| CoreError::Other(format!("MySQL connect failed: {}", describe_error(&e))))?;
        Ok((conn, bridge))
    }

    async fn open_connection(&self) -> Result<Connection> {
        tokio::time::timeout(STARTUP_TIMEOUT, self.start_session())
            .await
            .map_err(|_| {
                CoreError::Other(format!(
                    "MySQL did not finish connecting within {}s",
                    STARTUP_TIMEOUT.as_secs()
                ))
            })?
    }

    async fn start_session(&self) -> Result<Connection> {
        let (mut conn, bridge) = self.dial().await?;
        let version: Option<String> = conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(|e| CoreError::Other(format!("MySQL session setup failed: {}", describe_error(&e))))?;
        let mariadb = version.as_deref().is_some_and(|v| v.to_ascii_lowercase().contains("mariadb"));
        let timeout = self.opts.limits.statement_timeout;
        let mut setup = vec![if mariadb {
            format!("SET SESSION max_statement_time = {}", timeout.as_secs_f64())
        } else {
            format!("SET SESSION max_execution_time = {}", timeout.as_millis())
        }];
        if self.opts.read_only {
            setup.push("SET SESSION TRANSACTION READ ONLY".to_string());
        }
        for statement in setup {
            conn.query_drop(statement)
                .await
                .map_err(|e| CoreError::Other(format!("MySQL session setup failed: {}", describe_error(&e))))?;
        }
        let id = conn.id();
        info!(host = %self.opts.host, mariadb, read_only = self.opts.read_only, "MySQL connected");
        Ok(Connection {
            conn,
            id,
            _bridge: bridge,
            reusable: true,
        })
    }

    /// Try to `KILL QUERY` on connection `id` from a second connection,
    /// bounded in time. Best effort: the second connection may fail to
    /// open, and a sent kill is not proof that the server stopped the query.
    async fn send_cancel(&self, id: u32) -> Result<()> {
        self.cancel_sent.store(true, Ordering::SeqCst);
        let kill = async {
            let (mut killer, _bridge) = self.dial().await?;
            let result = killer
                .query_drop(format!("KILL QUERY {id}"))
                .await
                .map_err(|e| CoreError::Other(format!("MySQL cancel failed: {}", describe_error(&e))));
            let _ = killer.disconnect().await;
            result
        };
        tokio::time::timeout(CANCEL_SEND_TIMEOUT, kill)
            .await
            .map_err(|_| CoreError::Other("MySQL KILL QUERY could not be sent in time".into()))?
    }

    /// Transaction start, statement and cleanup. `Err` for a broken
    /// connection; the caller bounds the whole call in time.
    async fn execute(&self, conn: &mut Conn, id: u32, sql: &str) -> Result<QueryOutcome> {
        if self.opts.read_only {
            conn.query_drop("START TRANSACTION READ ONLY")
                .await
                .map_err(connection_error)?;
            // Exactly one statement: the server refuses to prepare several.
            match conn.prep(sql).await {
                Ok(stmt) => conn.close(stmt).await.map_err(connection_error)?,
                Err(e) => {
                    let mut outcome = server_failure(e)?;
                    if let (Some(err), true) = (&mut outcome.error, outcome.code == Some(ER_UNSUPPORTED_PS)) {
                        err.push_str("\n(read-only mode runs only statements the server can prepare)");
                    }
                    self.rollback(conn).await?;
                    return Ok(outcome);
                }
            }
        }
        let outcome = self.collect(conn, id, sql).await?;
        if outcome.abandoned {
            // The rest of the result was killed; draining it for ROLLBACK
            // could surface the kill as a connection error. The connection
            // is retired instead, which ends the transaction.
            self.cancel_sent.store(true, Ordering::SeqCst);
        } else if self.opts.read_only {
            self.rollback(conn).await?;
        }
        Ok(outcome)
    }

    async fn rollback(&self, conn: &mut Conn) -> Result<()> {
        conn.query_drop("ROLLBACK").await.map_err(connection_error)
    }

    /// Run `sql` and read its result sets with the limits applied.
    async fn collect(&self, conn: &mut Conn, id: u32, sql: &str) -> Result<QueryOutcome> {
        let limits = self.opts.limits;
        let read_only = self.opts.read_only;
        let mut out = String::new();
        let mut total_rows = 0usize;
        let mut total_bytes = 0usize;
        let mut cut = false;
        let mut stopped_early = false;
        let mut result = match conn.query_iter(sql).await {
            Ok(r) => r,
            Err(e) => return server_failure(e),
        };
        loop {
            let columns: Vec<String> = result
                .columns_ref()
                .iter()
                .map(|c| c.name_str().into_owned())
                .collect();
            // Read before `next()`: at the end of a set it moves on to the next.
            let affected = result.affected_rows();
            let mut rows: Vec<Vec<Option<String>>> = Vec::new();
            let mut set_truncated = cut;
            loop {
                let row = match result.next().await {
                    Ok(Some(row)) => row,
                    Ok(None) => break,
                    Err(e) => {
                        if !columns.is_empty() {
                            out.push_str(&render(&columns, &rows, limits, set_truncated));
                        }
                        let mut failure = server_failure(e)?;
                        out.push_str(&failure.stdout);
                        failure.stdout = out;
                        return Ok(failure);
                    }
                };
                if cut {
                    continue; // write mode past a limit: keep reading, keep nothing
                }
                let cells: Vec<Option<String>> = (0..row.len())
                    .map(|i| row.as_ref(i).and_then(value_text).map(|v| escape_cell(&v)))
                    .collect();
                let bytes: usize = cells.iter().map(|c| c.as_ref().map_or(4, String::len)).sum();
                if total_rows >= limits.max_rows || total_bytes + bytes > limits.max_bytes {
                    cut = true;
                    set_truncated = true;
                    if read_only {
                        stopped_early = true;
                        break;
                    }
                    continue;
                }
                total_rows += 1;
                total_bytes += bytes;
                rows.push(cells);
            }
            if columns.is_empty() {
                out.push_str(&format!("OK ({affected} rows affected)\n"));
            } else {
                out.push_str(&render(&columns, &rows, limits, set_truncated));
            }
            if stopped_early || result.is_empty() {
                break;
            }
        }
        if stopped_early {
            drop(result);
            if let Err(e) = self.send_cancel(id).await {
                debug!(error = %e, "could not kill the rest of a truncated result");
            }
        }
        Ok(QueryOutcome {
            stdout: out,
            error: None,
            code: None,
            abandoned: stopped_early,
        })
    }
}

fn render(columns: &[String], rows: &[Vec<Option<String>>], limits: DbLimits, truncated: bool) -> String {
    render_table(columns, rows, limits.max_rows, limits.max_bytes, truncated).text
}

/// Text of a value from the text protocol: bytes as (lossy) UTF-8, `None`
/// for SQL NULL. Other variants only come from the binary protocol.
fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::NULL => None,
        Value::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        Value::Int(v) => Some(v.to_string()),
        Value::UInt(v) => Some(v.to_string()),
        Value::Float(v) => Some(v.to_string()),
        Value::Double(v) => Some(v.to_string()),
        other => Some(format!("{other:?}")),
    }
}

/// Output of one query: the rendered result and the server's error.
struct QueryOutcome {
    stdout: String,
    error: Option<String>,
    code: Option<u16>,
    /// The client stopped reading and killed the rest of the result.
    abandoned: bool,
}

/// A server error becomes a failed query; anything else (I/O, protocol,
/// driver) is a broken connection.
fn server_failure(e: mysql_async::Error) -> Result<QueryOutcome> {
    match &e {
        mysql_async::Error::Server(s) => Ok(QueryOutcome {
            stdout: String::new(),
            error: Some(describe_error(&e)),
            code: Some(s.code),
            abandoned: false,
        }),
        _ => Err(connection_error(e)),
    }
}

fn connection_error(e: mysql_async::Error) -> CoreError {
    CoreError::Other(format!("MySQL connection error: {}", describe_error(&e)))
}

/// `ERROR <code> (<sqlstate>): <message>` for a server error, the driver's
/// text otherwise. Never the password.
fn describe_error(e: &mysql_async::Error) -> String {
    match e {
        mysql_async::Error::Server(s) => format!("ERROR {} ({}): {}", s.code, s.state, s.message),
        other => other.to_string(),
    }
}

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Clears the active-query slot however the query ends.
struct ActiveGuard<'a>(&'a StdMutex<Option<u32>>);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        *lock(self.0) = None;
    }
}

#[async_trait::async_trait]
impl CommandExecutor for MysqlExecutor {
    /// Run `command` as SQL: a text table (`exit_code` 0) or the server's
    /// error in `stderr` (`exit_code` 1). `Err` for a broken connection or a
    /// query past its time budget.
    async fn run(&self, command: &str) -> Result<CommandResult> {
        let mut guard = self.conn.lock().await;
        // Reconnect only here — before anything of this query is sent.
        if guard.as_ref().is_none_or(|c| !c.reusable) {
            *guard = None;
            *guard = Some(self.open_connection().await?);
        }
        let Some(conn) = guard.as_mut() else {
            return Err(CoreError::Other("MySQL connection unavailable".into()));
        };
        conn.reusable = false;
        let id = conn.id;
        self.cancel_sent.store(false, Ordering::SeqCst);

        let start = Instant::now();
        let outcome = {
            *lock(&self.active) = Some(id);
            let _active = ActiveGuard(&self.active);
            tokio::time::timeout(self.budget, self.execute(&mut conn.conn, id, command)).await
        };
        let outcome = match outcome {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                *guard = None;
                return Err(e);
            }
            Err(_) => {
                warn!("MySQL query outlived its time budget, trying KILL QUERY");
                let sent = self.send_cancel(id).await;
                *guard = None;
                let note = match sent {
                    Ok(()) => "KILL QUERY was sent",
                    Err(_) => "KILL QUERY could not be sent",
                };
                return Err(CoreError::Other(format!(
                    "MySQL query did not finish within {}s; {note} and the connection was closed — the statement may still have run",
                    self.budget.as_secs()
                )));
            }
        };
        if self.cancel_sent.swap(false, Ordering::SeqCst) {
            *guard = None;
        } else {
            conn.reusable = true;
        }
        Ok(CommandResult {
            stdout: outcome.stdout,
            stderr: outcome.error.clone().unwrap_or_default(),
            exit_code: Some(if outcome.error.is_some() { 1 } else { 0 }),
            duration: start.elapsed(),
            cwd: None,
        })
    }

    /// `KILL QUERY` the running statement. With no query running there is
    /// nothing to cancel.
    async fn cancel(&self) -> Result<()> {
        // Check, capture the target and mark retirement in one step.
        let id = {
            let active = lock(&self.active);
            let Some(id) = *active else {
                return Ok(());
            };
            self.cancel_sent.store(true, Ordering::SeqCst);
            id
        };
        self.send_cancel(id).await
    }
}

#[cfg(test)]
mod tests;
