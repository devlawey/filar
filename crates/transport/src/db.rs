//! Database executors over an SSH tunnel (#720).
//!
//! The database client lives in this process and speaks the server's native
//! wire protocol over an [`SshTunnel`]: neither the SSH host nor the user's
//! machine needs `psql` or any other client installed, and nothing is started
//! on the remote side (invariant 1).
//!
//! This module holds what every database executor shares: the stream opener
//! (a fresh tunnel per connection and per cancel request), result limits,
//! the TLS policy and the text-table rendering of a result set.
//!
//! - [`postgres`] (feature `postgres`) talks to the server over the tunnel
//!   stream directly;
//! - [`mysql`] (feature `mysql`) needs a TCP address, so it goes through a
//!   one-shot `127.0.0.1` bridge to the tunnel (see the module docs).

#[cfg(feature = "mysql")]
mod bridge;
#[cfg(feature = "mysql")]
pub mod mysql;
#[cfg(feature = "postgres")]
pub mod postgres;
mod table;
#[cfg(feature = "postgres")]
mod tls;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use filar_core::Result;

use crate::ssh::SshExecutor;
use crate::tunnel::SshTunnel;

pub use table::{render_table, RenderedTable};
#[cfg(feature = "postgres")]
pub(crate) use tls::DbTlsConnector;

/// TLS policy for the connection to a database server.
///
/// The connection already runs inside the SSH tunnel; TLS additionally
/// protects the hop from the SSH host to the database and proves the
/// server's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbTlsMode {
    /// No TLS: for servers without it, where the SSH tunnel is the only
    /// protection. Must be chosen explicitly.
    Disable,
    /// TLS with the certificate checked against the server's host name and
    /// a trusted root (the public web roots, plus `ca_file` — a PEM bundle —
    /// for a private CA). The default.
    VerifyFull {
        /// Extra trusted CA certificates (PEM), for a private CA.
        ca_file: Option<PathBuf>,
    },
}

impl Default for DbTlsMode {
    fn default() -> Self {
        Self::VerifyFull { ca_file: None }
    }
}

/// Default cap on rows shown from one query.
pub const DEFAULT_MAX_ROWS: usize = 1000;
/// Default cap on the bytes of rendered cells from one query.
pub const DEFAULT_MAX_BYTES: usize = 1024 * 1024;
/// Default server-side statement timeout.
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Limits applied to every query of a database executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbLimits {
    /// Rows kept from one query; the rest is cut off with a note.
    pub max_rows: usize,
    /// Bytes of cell text kept from one query; the rest is cut off with a note.
    pub max_bytes: usize,
    /// Server-side statement timeout; the client gives up a little later and
    /// cancels the query itself if the server did not.
    pub statement_timeout: Duration,
}

impl Default for DbLimits {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_MAX_ROWS,
            max_bytes: DEFAULT_MAX_BYTES,
            statement_timeout: DEFAULT_STATEMENT_TIMEOUT,
        }
    }
}

/// Opens a byte stream to the database server. Each connection and each
/// cancel request gets its own stream, so the opener is called more than once.
#[async_trait::async_trait]
pub trait DbStreamOpener: Send + Sync {
    /// Open a new stream to the database server.
    async fn open(&self) -> Result<SshTunnel>;
}

/// [`DbStreamOpener`] that opens a `direct-tcpip` tunnel on a tab's SSH
/// connection (#719) to the database `host:port` as seen from the SSH host.
pub struct SshTunnelOpener {
    exec: Arc<SshExecutor>,
    host: String,
    port: u16,
    timeout: Duration,
}

impl SshTunnelOpener {
    /// Opener for `host:port` behind `exec`, each open bounded by `timeout`.
    pub fn new(exec: Arc<SshExecutor>, host: &str, port: u16, timeout: Duration) -> Self {
        Self {
            exec,
            host: host.to_string(),
            port,
            timeout,
        }
    }
}

#[async_trait::async_trait]
impl DbStreamOpener for SshTunnelOpener {
    async fn open(&self) -> Result<SshTunnel> {
        self.exec.open_tunnel(&self.host, self.port, self.timeout).await
    }
}
