//! PostgreSQL executor over an SSH tunnel (#720).
//!
//! [`PostgresExecutor`] is a [`CommandExecutor`] whose "command" is SQL. It
//! talks the PostgreSQL wire protocol itself (tokio-postgres) over a stream
//! from a [`DbStreamOpener`] — in filar, a `direct-tcpip` tunnel on the
//! tab's SSH connection — so no `psql` is needed anywhere.
//!
//! # Read-only by default
//!
//! With [`PostgresOptions::read_only`] (the default) every query runs as
//! exactly one statement inside its own `BEGIN TRANSACTION READ ONLY` …
//! `ROLLBACK`. The single-statement rule is enforced by preparing the query
//! first (the server refuses to prepare several statements), so a query
//! cannot `COMMIT` its way out of the read-only transaction and write in a
//! second statement. The session also sets `default_transaction_read_only`.
//! The server itself rejects any write — this does not depend on parsing SQL
//! on our side.
//!
//! # Limits, timeout and cancel
//!
//! - `statement_timeout` is set on the session; the client waits a little
//!   longer and then cancels the query itself;
//! - rows past [`DbLimits::max_rows`] or [`DbLimits::max_bytes`] are not read:
//!   the client stops, cancels the rest on the server and says the output was
//!   truncated;
//! - [`CommandExecutor::cancel`] sends PostgreSQL's cancel request over a
//!   fresh stream; it takes no lock that a running query holds.
//!
//! # Secrets
//!
//! The password comes only from the [`SecretProvider`] under
//! [`PostgresOptions::password_secret`]. It is never logged and never part of
//! an error: errors are built from the server's message (which does not carry
//! the password) or from the I/O error.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use futures::{Stream, StreamExt};
use tokio::sync::Mutex;
use tokio_postgres::{AsyncMessage, CancelToken, Client, SimpleQueryMessage};
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use filar_core::{CoreError, Result, SecretProvider};

use super::table::escape_cell;
use super::{render_table, DbLimits, DbStreamOpener, DbTlsConnector, DbTlsMode};
use crate::{CommandExecutor, CommandResult};

/// Extra time the client waits beyond the server's `statement_timeout`
/// for the whole query (transaction start, statement, cleanup) before it
/// gives up, sends a cancel request and drops the connection.
const CLIENT_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// Bound on connecting: TLS and PostgreSQL startup plus session setup, after
/// the tunnel is open.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on sending one cancel request (opening its stream included).
const CANCEL_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// How to reach and use one PostgreSQL database.
#[derive(Debug, Clone)]
pub struct PostgresOptions {
    /// Database host name as the server certificate names it (also the
    /// tunnel target, as seen from the SSH host). Used for TLS verification.
    pub host: String,
    /// Database name.
    pub database: String,
    /// Database user.
    pub user: String,
    /// Name of the password in the [`SecretProvider`]; `None` for
    /// password-less authentication (trust, peer over the tunnel, …).
    pub password_secret: Option<String>,
    /// TLS policy; verify-full by default.
    pub tls: DbTlsMode,
    /// Run every query in a read-only transaction (default `true`).
    pub read_only: bool,
    /// Row, byte and time limits.
    pub limits: DbLimits,
}

impl PostgresOptions {
    /// Options with the defaults: verify-full TLS, read-only, default limits.
    pub fn new(host: &str, database: &str, user: &str) -> Self {
        Self {
            host: host.to_string(),
            database: database.to_string(),
            user: user.to_string(),
            password_secret: None,
            tls: DbTlsMode::default(),
            read_only: true,
            limits: DbLimits::default(),
        }
    }
}

/// An open connection and what its driver task collects.
struct Connection {
    client: Client,
    /// Server notices (`NOTICE`, `WARNING`) since the last query started.
    notices: Arc<StdMutex<Vec<String>>>,
    /// Task driving the connection; aborted when the connection is dropped,
    /// so a connection retired mid-response does not linger.
    driver: tokio::task::JoinHandle<()>,
    /// Cleared while a query runs and set again only after it finished
    /// cleanly: a `run` future dropped mid-query leaves the connection
    /// marked unusable, and the next query reconnects.
    reusable: bool,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// SQL executor for PostgreSQL over a [`DbStreamOpener`] (an SSH tunnel).
pub struct PostgresExecutor {
    opts: PostgresOptions,
    opener: Arc<dyn DbStreamOpener>,
    secrets: Arc<dyn SecretProvider>,
    tls: DbTlsConnector,
    /// Serialises queries; also holds the connection. `cancel()` never takes it.
    conn: Mutex<Option<Connection>>,
    /// Cancel token of the current connection, for `cancel()`.
    cancel_token: StdMutex<Option<CancelToken>>,
    /// Whether a query is running right now.
    running: AtomicBool,
    /// Set when a cancel request may have been sent for the current query.
    /// PostgreSQL cancels whatever its backend runs when the request lands,
    /// so a connection that got one is retired after the query instead of
    /// serving the next query a late cancel.
    cancel_sent: AtomicBool,
}

impl std::fmt::Debug for PostgresExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresExecutor")
            .field("host", &self.opts.host)
            .field("database", &self.opts.database)
            .field("user", &self.opts.user)
            .field("read_only", &self.opts.read_only)
            .finish_non_exhaustive()
    }
}

impl PostgresExecutor {
    /// Build the executor and connect once, so a wrong password, an
    /// unreachable server or a TLS failure shows up right away.
    pub async fn connect(
        opts: PostgresOptions,
        opener: Arc<dyn DbStreamOpener>,
        secrets: Arc<dyn SecretProvider>,
    ) -> Result<Self> {
        // Building the TLS config may read `ca_file`: keep it off the runtime.
        let tls = {
            let (mode, host) = (opts.tls.clone(), opts.host.clone());
            tokio::task::spawn_blocking(move || DbTlsConnector::new(&mode, &host))
                .await
                .map_err(|e| CoreError::Other(format!("TLS setup task failed: {e}")))??
        };
        let exec = Self {
            opts,
            opener,
            secrets,
            tls,
            conn: Mutex::new(None),
            cancel_token: StdMutex::new(None),
            running: AtomicBool::new(false),
            cancel_sent: AtomicBool::new(false),
        };
        {
            let mut conn = exec.conn.lock().await;
            *conn = Some(exec.open_connection().await?);
        }
        Ok(exec)
    }

    /// Options this executor was built with.
    pub fn options(&self) -> &PostgresOptions {
        &self.opts
    }

    /// Close the connection. The next query reconnects.
    pub async fn close(&self) {
        let mut conn = self.conn.lock().await;
        *conn = None;
        *lock(&self.cancel_token) = None;
    }

    async fn open_connection(&self) -> Result<Connection> {
        let mut config = tokio_postgres::Config::new();
        config
            .user(&self.opts.user)
            .dbname(&self.opts.database)
            .application_name("filar")
            .ssl_mode(if self.tls.enabled() {
                tokio_postgres::config::SslMode::Require
            } else {
                tokio_postgres::config::SslMode::Disable
            });
        if let Some(name) = &self.opts.password_secret {
            let secrets = Arc::clone(&self.secrets);
            let name = name.clone();
            // The provider may block (OS keyring): keep it off the runtime.
            let password = tokio::task::spawn_blocking(move || secrets.get(&name).map(Zeroizing::new))
                .await
                .map_err(|e| CoreError::Other(format!("secret lookup task failed: {e}")))??;
            config.password(password.as_bytes());
        }

        let stream = self.opener.open().await?;
        tokio::time::timeout(STARTUP_TIMEOUT, self.start_session(config, stream))
            .await
            .map_err(|_| {
                CoreError::Other(format!(
                    "PostgreSQL did not finish connecting within {}s",
                    STARTUP_TIMEOUT.as_secs()
                ))
            })?
    }

    /// TLS, startup, authentication and session setup on an open stream.
    /// Dropping this future (startup timeout) drops the partial connection
    /// and aborts its driver.
    async fn start_session(
        &self,
        config: tokio_postgres::Config,
        stream: crate::tunnel::SshTunnel,
    ) -> Result<Connection> {
        let (client, mut connection) = config
            .connect_raw(stream, self.tls.clone())
            .await
            .map_err(|e| CoreError::Other(format!("PostgreSQL connect failed: {}", describe_error(&e))))?;

        // Drive the connection; collect notices for the running query.
        let notices = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&notices);
        let driver = tokio::spawn(async move {
            let mut messages = futures::stream::poll_fn(move |cx| connection.poll_message(cx));
            while let Some(message) = messages.next().await {
                match message {
                    Ok(AsyncMessage::Notice(n)) => {
                        lock(&sink).push(format!("{}: {}", n.severity(), n.message()));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        debug!(error = %describe_error(&e), "PostgreSQL connection ended");
                        break;
                    }
                }
            }
        });
        let conn = Connection {
            client,
            notices,
            driver,
            reusable: true,
        };

        let timeout_ms = self.opts.limits.statement_timeout.as_millis();
        let mut setup = format!("SET statement_timeout = {timeout_ms}");
        if self.opts.read_only {
            setup.push_str("; SET default_transaction_read_only = on");
        }
        conn.client
            .batch_execute(&setup)
            .await
            .map_err(|e| CoreError::Other(format!("PostgreSQL session setup failed: {}", describe_error(&e))))?;

        *lock(&self.cancel_token) = Some(conn.client.cancel_token());
        info!(host = %self.opts.host, database = %self.opts.database, read_only = self.opts.read_only, "PostgreSQL connected");
        Ok(conn)
    }

    /// Send PostgreSQL's cancel request for the running query over a new
    /// stream, bounded in time. Best effort: the query may finish first, and
    /// a sent request is not proof that the server stopped the query. Marks
    /// the connection for retirement after the query.
    async fn send_cancel(&self) -> Result<()> {
        let Some(token) = lock(&self.cancel_token).clone() else {
            return Ok(());
        };
        self.cancel_sent.store(true, Ordering::SeqCst);
        let send = async {
            let stream = self.opener.open().await?;
            token
                .cancel_query_raw(stream, self.tls.clone())
                .await
                .map_err(|e| CoreError::Other(format!("PostgreSQL cancel failed: {}", describe_error(&e))))
        };
        tokio::time::timeout(CANCEL_SEND_TIMEOUT, send)
            .await
            .map_err(|_| CoreError::Other("PostgreSQL cancel request could not be sent in time".into()))?
    }

    /// Run `sql` on `client`, applying the limits: transaction start,
    /// statement and cleanup. Returns the rendered output and the server's
    /// error, if any; `Err` for a broken connection. The caller bounds the
    /// whole call in time.
    async fn execute(&self, client: &Client, sql: &str) -> Result<QueryOutcome> {
        if self.opts.read_only {
            client
                .batch_execute("BEGIN TRANSACTION READ ONLY")
                .await
                .map_err(connection_error)?;
            // Exactly one statement: the server refuses to prepare several.
            if let Err(e) = client.prepare(sql).await {
                let outcome = server_failure(e)?;
                self.rollback(client).await?;
                return Ok(outcome);
            }
        }
        let started = client.simple_query_raw(sql).await;
        let outcome = match started {
            Ok(stream) => self.collect(stream).await,
            Err(e) => server_failure(e),
        };
        if self.opts.read_only {
            self.rollback(client).await?;
        }
        outcome
    }

    async fn rollback(&self, client: &Client) -> Result<()> {
        client.batch_execute("ROLLBACK").await.map_err(connection_error)
    }

    /// Read result sets from `stream` until it ends or a limit is hit.
    ///
    /// Read-only: at a limit the client stops reading and cancels the rest —
    /// the transaction is rolled back anyway. Write mode: rows past a limit
    /// are discarded but the stream is read to its end, so success is
    /// reported only once the server has finished the whole batch.
    async fn collect(
        &self,
        stream: impl Stream<Item = std::result::Result<SimpleQueryMessage, tokio_postgres::Error>>,
    ) -> Result<QueryOutcome> {
        let limits = self.opts.limits;
        let mut stream = std::pin::pin!(stream);
        let mut out = String::new();
        let mut set = ResultSet::default();
        let mut total_rows = 0usize;
        let mut total_bytes = 0usize;
        let mut cut = false;
        let mut stopped_early = false;
        while let Some(next) = stream.next().await {
            match next {
                Ok(SimpleQueryMessage::RowDescription(columns)) => {
                    set.flush_into(&mut out, limits, false);
                    set.columns = columns.iter().map(|c| c.name().to_string()).collect();
                    set.has_columns = true;
                    // Past a query-wide limit every later set is cut too.
                    set.truncated = cut;
                }
                Ok(SimpleQueryMessage::Row(row)) => {
                    if cut {
                        continue; // write mode past a limit: keep reading, keep nothing
                    }
                    let mut cells = Vec::with_capacity(row.len());
                    for i in 0..row.len() {
                        let value = row.try_get(i).map_err(|e| {
                            CoreError::Other(format!(
                                "PostgreSQL returned column {i} that is not valid text: {e}"
                            ))
                        })?;
                        cells.push(value.map(escape_cell));
                    }
                    let bytes: usize = cells.iter().map(|c| c.as_ref().map_or(4, String::len)).sum();
                    if total_rows >= limits.max_rows || total_bytes + bytes > limits.max_bytes {
                        cut = true;
                        set.truncated = true;
                        if self.opts.read_only {
                            stopped_early = true;
                            break;
                        }
                        continue;
                    }
                    total_rows += 1;
                    total_bytes += bytes;
                    set.rows.push(cells);
                }
                Ok(SimpleQueryMessage::CommandComplete(n)) => {
                    if set.has_columns {
                        let truncated = set.truncated;
                        set.flush_into(&mut out, limits, truncated);
                    } else {
                        out.push_str(&format!("OK ({n} rows affected)\n"));
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    let mut failure = server_failure(e)?;
                    let truncated = set.truncated;
                    set.flush_into(&mut out, limits, truncated);
                    out.push_str(&failure.stdout);
                    failure.stdout = out;
                    return Ok(failure);
                }
            }
        }
        if stopped_early {
            // Stop the server from producing the rest of the result.
            if let Err(e) = self.send_cancel().await {
                debug!(error = %e, "could not cancel the rest of a truncated result");
            }
        }
        let truncated = set.truncated;
        set.flush_into(&mut out, limits, truncated);
        Ok(QueryOutcome {
            stdout: out,
            error: None,
        })
    }
}

/// Rows of the result set being read.
#[derive(Default)]
struct ResultSet {
    columns: Vec<String>,
    /// Cells already escaped for display (see [`escape_cell`]); counted
    /// against one query-wide byte budget in that form.
    rows: Vec<Vec<Option<String>>>,
    has_columns: bool,
    /// Rows of this set were dropped by a limit.
    truncated: bool,
}

impl ResultSet {
    fn flush_into(&mut self, out: &mut String, limits: DbLimits, truncated: bool) {
        if !self.has_columns {
            return;
        }
        // Rows were already capped while reading; the limits here only name
        // them in the truncation note.
        let table = render_table(
            &self.columns,
            &self.rows,
            limits.max_rows,
            limits.max_bytes,
            truncated,
        );
        out.push_str(&table.text);
        *self = ResultSet::default();
    }
}

/// Output of one query: the rendered result and the server's error text.
struct QueryOutcome {
    stdout: String,
    error: Option<String>,
}

/// A server-side error becomes a failed query; a broken connection stays an
/// `Err`.
fn server_failure(e: tokio_postgres::Error) -> Result<QueryOutcome> {
    if e.as_db_error().is_some() && !e.is_closed() {
        Ok(QueryOutcome {
            stdout: String::new(),
            error: Some(describe_error(&e)),
        })
    } else {
        Err(connection_error(e))
    }
}

fn connection_error(e: tokio_postgres::Error) -> CoreError {
    CoreError::Other(format!("PostgreSQL connection error: {}", describe_error(&e)))
}

/// Human-readable text of a tokio-postgres error: the server's severity,
/// SQLSTATE, message, detail and hint, or the I/O cause. Never the password.
fn describe_error(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => {
            let mut text = format!("{} {}: {}", db.severity(), db.code().code(), db.message());
            if let Some(detail) = db.detail() {
                text.push_str(&format!("\nDETAIL: {detail}"));
            }
            if let Some(hint) = db.hint() {
                text.push_str(&format!("\nHINT: {hint}"));
            }
            text
        }
        None => e.to_string(),
    }
}

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Clears the "running" flag however the query ends.
struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl CommandExecutor for PostgresExecutor {
    /// Run `command` as SQL and return the result as a text table
    /// (`exit_code` 0), or the server's error in `stderr` (`exit_code` 1).
    /// Server notices go to `stderr` as well.
    async fn run(&self, command: &str) -> Result<CommandResult> {
        let start = Instant::now();
        let mut guard = self.conn.lock().await;
        // Reconnect only here — before anything of this query is sent.
        let stale = guard
            .as_ref()
            .is_none_or(|c| !c.reusable || c.client.is_closed());
        if stale {
            *guard = None;
            *guard = Some(self.open_connection().await?);
        }
        let Some(conn) = guard.as_mut() else {
            return Err(CoreError::Other("PostgreSQL connection unavailable".into()));
        };
        lock(&conn.notices).clear();
        // Until the query has finished cleanly the connection must not be
        // reused — not even if this future is dropped half-way.
        conn.reusable = false;
        self.cancel_sent.store(false, Ordering::SeqCst);

        let budget = self.opts.limits.statement_timeout + CLIENT_TIMEOUT_GRACE;
        self.running.store(true, Ordering::SeqCst);
        let outcome = {
            let _running = RunningGuard(&self.running);
            tokio::time::timeout(budget, self.execute(&conn.client, command)).await
        };
        let notices = std::mem::take(&mut *lock(&conn.notices));
        let outcome = match outcome {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                // The connection is in an unknown state: start clean next time.
                *guard = None;
                *lock(&self.cancel_token) = None;
                return Err(e);
            }
            Err(_) => {
                warn!("PostgreSQL query outlived its time budget, cancelling");
                let sent = self.send_cancel().await;
                *guard = None;
                *lock(&self.cancel_token) = None;
                let note = match sent {
                    Ok(()) => "a cancel request was sent",
                    Err(_) => "the cancel request could not be sent",
                };
                return Err(CoreError::Other(format!(
                    "PostgreSQL query did not finish within {}s; {note} and the connection was closed — the statement may still have run",
                    budget.as_secs()
                )));
            }
        };
        if self.cancel_sent.swap(false, Ordering::SeqCst) {
            // A cancel request may still be on its way to this backend: do
            // not let it hit the next query.
            *guard = None;
            *lock(&self.cancel_token) = None;
        } else {
            conn.reusable = true;
        }

        let mut stderr = notices.join("\n");
        if let Some(err) = &outcome.error {
            if !stderr.is_empty() {
                stderr.push('\n');
            }
            stderr.push_str(err);
        }
        Ok(CommandResult {
            stdout: outcome.stdout,
            stderr,
            exit_code: Some(if outcome.error.is_some() { 1 } else { 0 }),
            duration: start.elapsed(),
            cwd: None,
        })
    }

    /// Cancel the running query with PostgreSQL's cancel request. With no
    /// query running there is nothing to cancel.
    async fn cancel(&self) -> Result<()> {
        // Flag first, then look: if the query is still running at the look,
        // `run` sees the flag when it finishes and retires the connection.
        self.cancel_sent.store(true, Ordering::SeqCst);
        if !self.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.send_cancel().await
    }
}

#[cfg(test)]
mod tests;
