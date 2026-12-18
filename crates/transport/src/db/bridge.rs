//! One-shot `127.0.0.1` bridge from a local TCP port to a tunnel (#721).
//!
//! `mysql_async` can only dial a TCP address or a unix socket — it cannot run
//! over a stream it is handed. The bridge gives it an address: the tunnel to
//! the database is opened first, then a listener is bound on `127.0.0.1` with
//! an ephemeral port, and the **first** connection to it is joined to the
//! tunnel. The listener is closed right after that accept (or when the
//! startup deadline passes), so the port exists only for the moment the
//! client connects. This is the "local port only on 127.0.0.1, ephemeral,
//! closed with the operation" form allowed for tunnels in #719.
//!
//! Residual risk, stated plainly: while the listener is up (between binding
//! and the client's connect — normally well under a millisecond), another
//! local process could connect first, or connect and then re-bind the port,
//! and so stand between our client and the tunnel. Relaying to the real
//! server it gains nothing it could not get with the database credentials.
//! Impersonating the server is what matters:
//! - with TLS verify-full (the default) it cannot present a certificate for
//!   the database host name, so the handshake fails before any credential
//!   is sent;
//! - with `DbTlsMode::Disable` it can complete the handshake itself: under
//!   `caching_sha2_password` the client then encrypts the password with a
//!   key the impersonator chose, so the password is exposed; under
//!   `mysql_native_password` only a scramble (an offline-crackable hash).
//!
//! So TLS off is safe for passwords only where no untrusted local process
//! runs. The listener never accepts a second connection.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use filar_core::{CoreError, Result};

use super::DbStreamOpener;

/// A bridged tunnel: the local address to dial and the task joining the
/// first connection to it with the tunnel. Dropping it aborts the task,
/// which closes both the local socket and the tunnel.
pub(crate) struct Bridge {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Bridge {
    /// Local address the database client must dial.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Open a tunnel through `opener` and expose it on a one-shot `127.0.0.1`
/// listener that waits at most `accept_timeout` for its single connection.
pub(crate) async fn open_bridge(
    opener: &Arc<dyn DbStreamOpener>,
    accept_timeout: Duration,
) -> Result<Bridge> {
    let mut tunnel = opener.open().await?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| CoreError::Other(format!("cannot bind a local port for the database tunnel: {e}")))?;
    let addr = listener
        .local_addr()
        .map_err(|e| CoreError::Other(format!("cannot read the local tunnel port: {e}")))?;
    let task = tokio::spawn(async move {
        let accepted = tokio::time::timeout(accept_timeout, listener.accept()).await;
        // One connection only: the listener goes away whatever happened.
        drop(listener);
        let mut local = match accepted {
            Ok(Ok((socket, peer))) => {
                debug!(%peer, "database bridge connected");
                socket
            }
            Ok(Err(e)) => {
                warn!(error = %e, "database bridge accept failed");
                return;
            }
            Err(_) => {
                debug!("database bridge: nobody connected in time");
                return;
            }
        };
        let _ = local.set_nodelay(true);
        if let Err(e) = tokio::io::copy_bidirectional(&mut local, &mut tunnel).await {
            debug!(error = %e, "database bridge closed");
        }
    });
    Ok(Bridge { addr, task })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::SshTunnel;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::net::TcpStream;
    use tokio::sync::Mutex;

    struct OneStream(Mutex<Option<DuplexStream>>);

    #[async_trait::async_trait]
    impl DbStreamOpener for OneStream {
        async fn open(&self) -> Result<SshTunnel> {
            let s = self.0.lock().await.take().expect("opened twice");
            Ok(SshTunnel::from_io(s, "db", 3306))
        }
    }

    fn opener() -> (Arc<dyn DbStreamOpener>, DuplexStream) {
        let (ours, theirs) = duplex(1024);
        (Arc::new(OneStream(Mutex::new(Some(ours)))), theirs)
    }

    #[tokio::test]
    async fn first_connection_is_joined_to_the_tunnel() {
        let (opener, mut far) = opener();
        let bridge = open_bridge(&opener, Duration::from_secs(5)).await.unwrap();
        assert!(bridge.addr().ip().is_loopback());
        let mut client = TcpStream::connect(bridge.addr()).await.unwrap();
        client.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        far.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        far.write_all(b"world").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"world");
    }

    #[tokio::test]
    async fn second_connection_is_refused() {
        let (opener, mut far) = opener();
        let bridge = open_bridge(&opener, Duration::from_secs(5)).await.unwrap();
        let mut first = TcpStream::connect(bridge.addr()).await.unwrap();
        // A byte through the tunnel proves the task accepted — and so already
        // dropped the listener.
        first.write_all(b"x").await.unwrap();
        let mut byte = [0u8; 1];
        far.read_exact(&mut byte).await.unwrap();
        assert!(TcpStream::connect(bridge.addr()).await.is_err());
    }

    #[tokio::test]
    async fn listener_closes_when_nobody_connects_in_time() {
        let (opener, mut far) = opener();
        let bridge = open_bridge(&opener, Duration::from_millis(20)).await.unwrap();
        // The task drops the listener, then ends and drops the tunnel: EOF
        // on the far side means the listener is gone.
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), far.read_to_end(&mut rest))
            .await
            .expect("the bridge task did not give up")
            .unwrap();
        assert!(TcpStream::connect(bridge.addr()).await.is_err());
    }

    #[tokio::test]
    async fn dropping_the_bridge_closes_the_tunnel() {
        let (opener, mut far) = opener();
        let bridge = open_bridge(&opener, Duration::from_secs(5)).await.unwrap();
        let _client = TcpStream::connect(bridge.addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(bridge);
        let mut rest = Vec::new();
        let n = tokio::time::timeout(Duration::from_secs(2), far.read_to_end(&mut rest))
            .await
            .expect("tunnel not closed")
            .unwrap();
        assert_eq!(n, 0);
    }
}
