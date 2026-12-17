//! SSH tunnel (`direct-tcpip`) over an existing SSH connection (#719).
//!
//! A tunnel is a byte stream from the local client to `host:port` *as seen
//! from the SSH server*: the client asks sshd to open a TCP connection on its
//! behalf (RFC 4254 §7.2, the same mechanism as `ssh -L`) and carries the bytes
//! inside the already authenticated SSH connection of the tab.
//!
//! # Form: an in-process stream, no local listener
//!
//! [`SshTunnel`] is an [`AsyncRead`] + [`AsyncWrite`] value handed straight to
//! the consumer (a database client, #720/#721). No local port is opened, so no
//! other process on the user's machine can reach the tunnel, and there is no
//! listener to forget to close. A consumer that insists on a socket address
//! is the only reason to add a `127.0.0.1` ephemeral listener later.
//!
//! # Lifecycle
//!
//! The tunnel belongs to the operation that opened it:
//! - dropping the [`SshTunnel`] closes the SSH channel (and with it the TCP
//!   connection sshd made); [`SshTunnel::close`] does the same after sending
//!   EOF first, for a polite shutdown;
//! - closing the tab's connection closes every tunnel on it;
//! - opening is bounded by one timeout that also covers taking the session;
//!   if sshd accepts after the caller has gone (timeout, cancelled
//!   operation), the late channel is closed right away;
//! - an executor reconnect disconnects the old connection, and its tunnels
//!   with it.
//!
//! Nothing is installed, copied or started on the remote side (invariant 1):
//! sshd's own forwarding does the work and keeps nothing once the channel is
//! closed. Host key and authentication are those of the tab's connection — a
//! tunnel never opens a connection of its own.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::oneshot;

use filar_core::{CoreError, Result};

/// How long opening a tunnel may take by default: sshd answers only once its
/// own TCP connect to the target has finished (or failed).
pub const DEFAULT_TUNNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Originator reported to sshd in the `direct-tcpip` request. There is no
/// local listener (see the module docs), so the stream originates in-process.
pub(crate) const ORIGINATOR_ADDRESS: &str = "127.0.0.1";
/// Originator port reported to sshd: no local socket, hence `0`.
pub(crate) const ORIGINATOR_PORT: u32 = 0;

/// Longest host name accepted for a tunnel target (DNS limit).
const MAX_HOST_LEN: usize = 253;

/// Any byte stream a tunnel can run over: the russh channel stream in
/// production, an in-memory duplex in tests.
pub trait TunnelIo: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> TunnelIo for T {}

/// An open `direct-tcpip` tunnel: a bidirectional byte stream to
/// [`host`](Self::host):[`port`](Self::port) through the tab's SSH connection.
///
/// Dropping it closes the tunnel. See the [module docs](self) for the
/// lifecycle.
pub struct SshTunnel {
    io: Box<dyn TunnelIo>,
    host: String,
    port: u16,
}

impl SshTunnel {
    /// Wrap an already open stream (the channel stream, or a mock in tests).
    pub(crate) fn from_io(io: impl TunnelIo + 'static, host: &str, port: u16) -> Self {
        Self {
            io: Box::new(io),
            host: host.to_string(),
            port,
        }
    }

    /// Target host, as resolved by the SSH server.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Target port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Close the tunnel: send EOF so the far side sees an orderly end of
    /// stream, then close the channel. An error while sending EOF (the
    /// connection is already gone) is returned, but the channel is closed
    /// either way.
    pub async fn close(mut self) -> Result<()> {
        let shutdown = self.io.shutdown().await;
        drop(self);
        shutdown.map_err(CoreError::Io)
    }
}

impl fmt::Debug for SshTunnel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshTunnel")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl AsyncRead for SshTunnel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshTunnel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Check a tunnel target before anything goes on the wire: a non-empty host
/// of at most 253 bytes without whitespace or control characters, and a
/// non-zero port.
pub fn validate_tunnel_target(host: &str, port: u16) -> Result<()> {
    if host.is_empty() {
        return Err(CoreError::Other("tunnel target host is empty".into()));
    }
    if host.len() > MAX_HOST_LEN {
        return Err(CoreError::Other(format!(
            "tunnel target host is longer than {MAX_HOST_LEN} bytes"
        )));
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CoreError::Other(
            "tunnel target host contains whitespace or control characters".into(),
        ));
    }
    if port == 0 {
        return Err(CoreError::Other("tunnel target port must not be 0".into()));
    }
    Ok(())
}

/// Run `open` in its own task and deliver its result on the returned
/// receiver. If nobody is listening any more when an open succeeds (the
/// caller timed out or was cancelled), the opened value goes to
/// `close_orphan` instead of being dropped silently — for an SSH channel
/// that means sending `CLOSE`, so a late `direct-tcpip` confirmation does not
/// leave a channel open until the connection ends.
pub(crate) fn spawn_open<T, F, C, CF>(open: F, close_orphan: C) -> oneshot::Receiver<Result<T>>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
    C: FnOnce(T) -> CF + Send + 'static,
    CF: Future<Output = ()> + Send,
{
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = open.await;
        if let Err(Ok(orphan)) = tx.send(result) {
            close_orphan(orphan).await;
        }
    });
    rx
}

/// Wait for the result of [`spawn_open`]. A vanished opener task (runtime
/// shutting down) is an error, not a hang.
pub(crate) async fn await_open<T>(pending: oneshot::Receiver<Result<T>>) -> Result<T> {
    pending
        .await
        .map_err(|_| CoreError::Other("the tunnel opener stopped before an answer".into()))?
}

/// Run the channel-opening future `open` with a deadline; on expiry the
/// future is dropped (which abandons the request) and a timeout error naming
/// the target is returned.
pub(crate) async fn open_with_timeout<T, F>(
    open: F,
    timeout: Duration,
    host: &str,
    port: u16,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    tokio::time::timeout(timeout, open).await.map_err(|_| {
        CoreError::Other(format!(
            "timed out after {}s opening an SSH tunnel to {host}:{port}",
            timeout.as_secs_f32()
        ))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt};

    #[tokio::test]
    async fn tunnel_carries_bytes_both_ways() {
        let (ours, mut theirs) = duplex(64);
        let mut tunnel = SshTunnel::from_io(ours, "db.internal", 5432);

        tunnel.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        theirs.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        theirs.write_all(b"pong").await.unwrap();
        tunnel.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        assert_eq!(tunnel.host(), "db.internal");
        assert_eq!(tunnel.port(), 5432);
    }

    #[tokio::test]
    async fn close_sends_eof_to_the_far_side() {
        let (ours, mut theirs) = duplex(64);
        let tunnel = SshTunnel::from_io(ours, "db", 5432);
        tunnel.close().await.unwrap();
        let mut rest = Vec::new();
        assert_eq!(theirs.read_to_end(&mut rest).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn drop_closes_the_stream() {
        let (ours, mut theirs) = duplex(64);
        drop(SshTunnel::from_io(ours, "db", 5432));
        let mut rest = Vec::new();
        assert_eq!(theirs.read_to_end(&mut rest).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn opening_times_out_with_the_target_in_the_error() {
        let pending = std::future::pending::<Result<()>>();
        let err = open_with_timeout(pending, Duration::from_millis(20), "db", 5432)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("timed out"), "{text}");
        assert!(text.contains("db:5432"), "{text}");
    }

    #[tokio::test]
    async fn opening_passes_through_the_result() {
        let ok = open_with_timeout(async { Ok(7) }, Duration::from_secs(1), "db", 1)
            .await
            .unwrap();
        assert_eq!(ok, 7);
        let refused = open_with_timeout(
            async { Err::<(), _>(CoreError::Other("refused".into())) },
            Duration::from_secs(1),
            "db",
            1,
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("refused"));
    }

    #[tokio::test]
    async fn spawned_open_delivers_to_a_waiting_caller() {
        let pending = spawn_open(async { Ok(5u8) }, |_v| async {});
        assert_eq!(await_open(pending).await.unwrap(), 5);
    }

    #[tokio::test]
    async fn spawned_open_passes_a_refusal_through() {
        let pending = spawn_open(
            async { Err::<u8, _>(CoreError::Other("refused".into())) },
            |_v| async {},
        );
        assert!(await_open(pending).await.unwrap_err().to_string().contains("refused"));
    }

    #[tokio::test]
    async fn late_open_after_the_caller_left_is_closed() {
        let (closed_tx, closed_rx) = oneshot::channel();
        let pending = spawn_open(
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(42u32)
            },
            move |v| async move {
                let _ = closed_tx.send(v);
            },
        );
        // The caller times out before the open finishes.
        let timed_out =
            open_with_timeout(await_open(pending), Duration::from_millis(5), "db", 5432).await;
        assert!(timed_out.is_err());
        let orphan = tokio::time::timeout(Duration::from_secs(2), closed_rx)
            .await
            .expect("the late channel was not handed to close_orphan")
            .unwrap();
        assert_eq!(orphan, 42);
    }

    #[test]
    fn target_validation() {
        assert!(validate_tunnel_target("db.internal", 5432).is_ok());
        assert!(validate_tunnel_target("10.0.0.5", 3306).is_ok());
        assert!(validate_tunnel_target("::1", 5432).is_ok());
        assert!(validate_tunnel_target("", 5432).is_err());
        assert!(validate_tunnel_target("db", 0).is_err());
        assert!(validate_tunnel_target("db internal", 5432).is_err());
        assert!(validate_tunnel_target("db\n", 5432).is_err());
        assert!(validate_tunnel_target(&"a".repeat(254), 5432).is_err());
    }

    #[test]
    fn debug_shows_only_the_target() {
        let (ours, _theirs) = duplex(8);
        let text = format!("{:?}", SshTunnel::from_io(ours, "db", 5432));
        assert!(text.contains("db") && text.contains("5432"), "{text}");
    }
}
