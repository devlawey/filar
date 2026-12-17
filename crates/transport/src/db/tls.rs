//! TLS policy of a database target and the rustls connector for it.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, TlsConnect, TlsStream};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};

use filar_core::{CoreError, Result};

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

/// TLS connector for tokio-postgres built from a [`DbTlsMode`]. With
/// [`DbTlsMode::Disable`] the connection never asks for TLS and this
/// connector is never called.
#[derive(Clone)]
pub(crate) struct DbTlsConnector {
    config: Option<Arc<ClientConfig>>,
    server_name: Option<ServerName<'static>>,
}

impl DbTlsConnector {
    /// Build the connector for `mode`, verifying the certificate against
    /// `host` (the database host name as the server's certificate names it).
    pub(crate) fn new(mode: &DbTlsMode, host: &str) -> Result<Self> {
        match mode {
            DbTlsMode::Disable => Ok(Self {
                config: None,
                server_name: None,
            }),
            DbTlsMode::VerifyFull { ca_file } => {
                let mut roots = RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                if let Some(path) = ca_file {
                    add_ca_file(&mut roots, path)?;
                }
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let config = ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|e| CoreError::Other(format!("database TLS setup failed: {e}")))?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                let server_name = ServerName::try_from(host.to_string()).map_err(|_| {
                    CoreError::Config(format!(
                        "database host {host:?} is not a valid TLS server name"
                    ))
                })?;
                Ok(Self {
                    config: Some(Arc::new(config)),
                    server_name: Some(server_name),
                })
            }
        }
    }

    /// Whether this connector asks for TLS at all.
    pub(crate) fn enabled(&self) -> bool {
        self.config.is_some()
    }
}

fn add_ca_file(roots: &mut RootCertStore, path: &Path) -> Result<()> {
    let certs = CertificateDer::pem_file_iter(path)
        .map_err(|e| CoreError::Config(format!("cannot read ca_file {}: {e}", path.display())))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| CoreError::Config(format!("bad certificate in ca_file {}: {e}", path.display())))?;
    if certs.is_empty() {
        return Err(CoreError::Config(format!(
            "ca_file {} holds no PEM certificate",
            path.display()
        )));
    }
    let (added, _ignored) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(CoreError::Config(format!(
            "no usable CA certificate in ca_file {}",
            path.display()
        )));
    }
    Ok(())
}

impl<S> TlsConnect<S> for DbTlsConnector
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = DbTlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<DbTlsStream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let (Some(config), Some(name)) = (self.config, self.server_name) else {
                return Err(io::Error::other("TLS is disabled for this database target"));
            };
            let tls = tokio_rustls::TlsConnector::from(config)
                .connect(name, stream)
                .await?;
            Ok(DbTlsStream(Box::new(tls)))
        })
    }
}

/// A rustls client stream as tokio-postgres wants it.
pub(crate) struct DbTlsStream<S>(Box<tokio_rustls::client::TlsStream<S>>);

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for DbTlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for DbTlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for DbTlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_full_is_the_default() {
        assert_eq!(DbTlsMode::default(), DbTlsMode::VerifyFull { ca_file: None });
        assert!(DbTlsConnector::new(&DbTlsMode::default(), "db.example.com")
            .unwrap()
            .enabled());
    }

    #[test]
    fn disable_builds_no_tls() {
        assert!(!DbTlsConnector::new(&DbTlsMode::Disable, "db").unwrap().enabled());
    }

    #[test]
    fn ip_address_is_a_valid_server_name() {
        assert!(DbTlsConnector::new(&DbTlsMode::default(), "10.0.0.5").is_ok());
    }

    #[test]
    fn missing_ca_file_is_a_config_error() {
        let mode = DbTlsMode::VerifyFull {
            ca_file: Some(PathBuf::from("/nonexistent/ca.pem")),
        };
        let err = DbTlsConnector::new(&mode, "db").err().unwrap();
        assert!(err.to_string().contains("ca_file"), "{err}");
    }

    #[test]
    fn ca_file_without_certificates_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pem");
        std::fs::write(&path, "not a certificate\n").unwrap();
        let mode = DbTlsMode::VerifyFull { ca_file: Some(path) };
        assert!(DbTlsConnector::new(&mode, "db").is_err());
    }

    #[test]
    fn private_ca_file_is_loaded() {
        let cert = rcgen::generate_simple_self_signed(vec!["db.internal".into()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, cert.cert.pem()).unwrap();
        let mode = DbTlsMode::VerifyFull { ca_file: Some(path) };
        assert!(DbTlsConnector::new(&mode, "db.internal").unwrap().enabled());
    }
}
