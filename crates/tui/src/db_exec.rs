//! The executor of a database tab (#724).
//!
//! A database tab keeps reads physically read-only: every query the SQL
//! gate classifies as a read runs on a **read-only** connection (one
//! statement in a `READ ONLY` transaction, rolled back — enforced by the
//! server, #720/#721), whatever the confirm mode. Anything else has already
//! been put to the user by the agent's gate (#722) and runs on a separate
//! **writable** connection, opened on the first such query. A tab whose
//! target is in a read-only host group has no writable connection at all:
//! the server refuses its writes.
//!
//! A query that would leave a transaction open (`BEGIN` without `COMMIT`)
//! is refused before it runs: each call stands alone, and an open
//! transaction would hold its locks across calls.
//!
//! The executor sits behind [`CommandExecutor`] like any other transport
//! (invariant 4); the gate's classification is repeated here only to pick
//! the connection.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use filar_core::{CoreError, DbEngine, Result};
use filar_transport::{CommandExecutor, CommandResult};

/// One database connection, closable.
#[async_trait]
pub trait DbConnection: CommandExecutor {
    /// Close the connection; the next query reconnects.
    async fn close(&self);
}

#[async_trait]
impl DbConnection for filar_transport::PostgresExecutor {
    async fn close(&self) {
        filar_transport::PostgresExecutor::close(self).await
    }
}

#[async_trait]
impl DbConnection for filar_transport::MysqlExecutor {
    async fn close(&self) {
        filar_transport::MysqlExecutor::close(self).await
    }
}

/// Opens the writable connection on demand.
pub type WriterFactory = Box<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<dyn DbConnection>>> + Send>>
        + Send
        + Sync,
>;

/// Error for a query that would leave a transaction open.
pub const OPEN_TRANSACTION_REFUSAL: &str = "refused: this query leaves a transaction open \
     (BEGIN without COMMIT or ROLLBACK). Each query in a database tab runs on its own; put \
     the whole change into one query or one statement.";

/// Reads on a read-only connection, confirmed writes on a writable one.
pub struct DbRoutingExecutor {
    engine: DbEngine,
    reader: Arc<dyn DbConnection>,
    /// `None` for a read-only target: no writable connection exists.
    writer_factory: Option<WriterFactory>,
    writer: StdMutex<Option<Arc<dyn DbConnection>>>,
    /// Serialises opening the writable connection; never held by `cancel`.
    opening: tokio::sync::Mutex<()>,
}

impl DbRoutingExecutor {
    /// A tab executor over `reader` (read-only), opening a writable
    /// connection through `writer_factory` when a write is run.
    pub fn new(engine: DbEngine, reader: Arc<dyn DbConnection>, writer_factory: Option<WriterFactory>) -> Self {
        Self {
            engine,
            reader,
            writer_factory,
            writer: StdMutex::new(None),
            opening: tokio::sync::Mutex::new(()),
        }
    }

    fn current_writer(&self) -> Option<Arc<dyn DbConnection>> {
        self.writer.lock().ok().and_then(|w| w.clone())
    }

    async fn writer(&self) -> Result<Option<Arc<dyn DbConnection>>> {
        let Some(factory) = &self.writer_factory else {
            return Ok(None);
        };
        if let Some(w) = self.current_writer() {
            return Ok(Some(w));
        }
        let _opening = self.opening.lock().await;
        if let Some(w) = self.current_writer() {
            return Ok(Some(w));
        }
        let w = factory().await?;
        if let Ok(mut slot) = self.writer.lock() {
            *slot = Some(w.clone());
        }
        Ok(Some(w))
    }

    /// Close both connections (the tab leaves the database or closes).
    pub async fn close(&self) {
        let _ = self.cancel().await;
        self.reader.close().await;
        let writer = self.writer.lock().ok().and_then(|mut w| w.take());
        if let Some(w) = writer {
            w.close().await;
        }
    }
}

#[async_trait]
impl CommandExecutor for DbRoutingExecutor {
    async fn run(&self, command: &str) -> Result<CommandResult> {
        if filar_agent::leaves_transaction_open(self.engine, command) {
            return Err(CoreError::Other(OPEN_TRANSACTION_REFUSAL.into()));
        }
        let read = filar_agent::classify_sql(self.engine, command).class == filar_agent::SqlClass::Read;
        if read {
            return self.reader.run(command).await;
        }
        match self.writer().await? {
            Some(writer) => writer.run(command).await,
            // A read-only target: the server refuses the write.
            None => self.reader.run(command).await,
        }
    }

    async fn cancel(&self) -> Result<()> {
        // No lock a running query holds: both connections take their own
        // cancel path (a cancel request / KILL QUERY on a fresh stream).
        let reader = self.reader.cancel().await;
        if let Some(writer) = self.current_writer() {
            writer.cancel().await?;
        }
        reader
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Records what ran on it.
    #[derive(Default)]
    struct Recording {
        ran: StdMutex<Vec<String>>,
        cancels: AtomicUsize,
        closed: AtomicUsize,
    }

    #[async_trait]
    impl CommandExecutor for Recording {
        async fn run(&self, command: &str) -> Result<CommandResult> {
            self.ran.lock().unwrap().push(command.to_string());
            Ok(CommandResult {
                stdout: "ok".into(),
                stderr: String::new(),
                exit_code: Some(0),
                duration: Duration::ZERO,
                cwd: None,
            })
        }

        async fn cancel(&self) -> Result<()> {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[async_trait]
    impl DbConnection for Recording {
        async fn close(&self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn routed(read_only: bool) -> (DbRoutingExecutor, Arc<Recording>, Arc<Recording>, Arc<AtomicUsize>) {
        let reader = Arc::new(Recording::default());
        let writer = Arc::new(Recording::default());
        let opened = Arc::new(AtomicUsize::new(0));
        let factory: Option<WriterFactory> = (!read_only).then(|| {
            let writer = writer.clone();
            let opened = opened.clone();
            Box::new(move || {
                let writer = writer.clone() as Arc<dyn DbConnection>;
                opened.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move { Ok(writer) })
                    as Pin<Box<dyn Future<Output = Result<Arc<dyn DbConnection>>> + Send>>
            }) as WriterFactory
        });
        let exec = DbRoutingExecutor::new(DbEngine::Postgres, reader.clone(), factory);
        (exec, reader, writer, opened)
    }

    #[tokio::test]
    async fn reads_use_the_read_only_connection_and_writes_open_the_writer_once() {
        let (exec, reader, writer, opened) = routed(false);
        exec.run("SELECT 1").await.unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 0, "no writer for a read");
        exec.run("UPDATE t SET a = 1 WHERE id = 2").await.unwrap();
        exec.run("DELETE FROM t WHERE id = 3").await.unwrap();
        // Unparsable text is a write too.
        exec.run("SELEC 1").await.unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 1, "the writer is opened once");
        assert_eq!(*reader.ran.lock().unwrap(), vec!["SELECT 1"]);
        assert_eq!(writer.ran.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_read_only_target_sends_everything_to_the_read_only_connection() {
        let (exec, reader, writer, opened) = routed(true);
        exec.run("DROP TABLE t").await.unwrap();
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        assert_eq!(*reader.ran.lock().unwrap(), vec!["DROP TABLE t"]);
        assert!(writer.ran.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_open_transaction_is_refused_before_it_runs() {
        let (exec, reader, writer, _) = routed(false);
        let err = exec.run("BEGIN").await.unwrap_err();
        assert!(err.to_string().contains("leaves a transaction open"), "{err}");
        assert!(reader.ran.lock().unwrap().is_empty());
        assert!(writer.ran.lock().unwrap().is_empty());
        exec.run("BEGIN; UPDATE t SET a = 1 WHERE id = 1; COMMIT").await.unwrap();
        assert_eq!(writer.ran.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cancel_reaches_both_connections_and_close_closes_both() {
        let (exec, reader, writer, _) = routed(false);
        exec.cancel().await.unwrap();
        assert_eq!(reader.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(writer.cancels.load(Ordering::SeqCst), 0, "no writer yet");
        exec.run("INSERT INTO t VALUES (1)").await.unwrap();
        exec.cancel().await.unwrap();
        assert_eq!(writer.cancels.load(Ordering::SeqCst), 1);
        exec.close().await;
        assert_eq!(reader.closed.load(Ordering::SeqCst), 1);
        assert_eq!(writer.closed.load(Ordering::SeqCst), 1);
    }
}
