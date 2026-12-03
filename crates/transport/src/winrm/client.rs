//! WSMan client operations for the WinRM executor (#708).
//!
//! [`WsmanClient`] owns the HTTP plumbing (one reqwest client per target,
//! TLS verification always on, `ca_file` only adds a private root) and the
//! authenticated session. The WSMan operations map onto the WinRM shell
//! lifecycle: Create (persistent shell), Command (the runspace-pool
//! carrier), Send (PSRP client → server), Receive (PSRP server → client),
//! Signal (terminate), Delete (close the shell).
//!
//! PSRP traffic flows inside the pool command's streams: exactly one WSMan
//! command carries the runspace pool; individual PowerShell pipelines are
//! PSRP-level and distinguished by their pipeline GUID on the shared
//! streams. `parse_receive` filters strictly on the runspace pool id and
//! the pipeline id so concurrent traffic can never leak across pipelines.

use std::sync::Arc;
use std::time::{Duration, Instant};

use filar_core::{CoreError, Result};
use uuid::Uuid;

use super::auth::AuthSession;
use super::protocol;

fn soap_error(message: impl Into<String>) -> CoreError {
    CoreError::Other(format!("WinRM request failed: {}", message.into()))
}

/// A verified WinRM session: one persistent shell, one runspace-pool
/// command, one PSRP runspace pool id.
#[derive(Debug, Clone)]
pub(crate) struct Session {
    pub(crate) shell_id: String,
    /// WSMan command id of the command carrying the runspace pool.
    pub(crate) pool_pid: Uuid,
    /// PSRP runspace pool id.
    pub(crate) rpid: Uuid,
    /// Negotiated PSRP protocol version ("2.2" or "2.3").
    pub(crate) protocol_version: String,
    pub(crate) client: Arc<WsmanClient>,
}

/// HTTP + authentication configuration for one target.
pub(crate) struct WsmanClient {
    http: reqwest::Client,
    auth: AuthSession,
    url: String,
    timeout: Duration,
    session_id: Uuid,
}

impl std::fmt::Debug for WsmanClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL contains only the host and port; no secret ever lives here.
        f.debug_struct("WsmanClient")
            .field("url", &self.url)
            .field("timeout", &self.timeout)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl WsmanClient {
    /// Build the HTTP client. TLS chain and hostname verification are always
    /// enabled: `ca_file` only ADDS a private root for targets with a
    /// self-signed or internal CA certificate; there is deliberately no
    /// option to accept an arbitrary certificate.
    pub(crate) async fn new(
        host: &str,
        port: u16,
        tls: bool,
        ca_file: Option<&std::path::Path>,
        auth: AuthSession,
        timeout: Duration,
    ) -> Result<Self> {
        let scheme = if tls { "https" } else { "http" };
        let url = format!("{scheme}://{host}:{port}/wsman");

        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .pool_max_idle_per_host(4);
        if tls {
            if let Some(ca_file) = ca_file {
                let pem = tokio::fs::read(ca_file).await.map_err(|error| {
                    CoreError::Config(format!(
                        "winrm ca_file {} cannot be read: {error}",
                        ca_file.display()
                    ))
                })?;
                let cert = reqwest::Certificate::from_pem(&pem).map_err(|error| {
                    CoreError::Config(format!("winrm ca_file is not a valid PEM certificate: {error}"))
                })?;
                builder = builder.add_root_certificate(cert);
            }
        }
        let http = builder
            .build()
            .map_err(|error| CoreError::ConnectionLost(format!("cannot build WinRM HTTP client: {error}")))?;

        Ok(Self {
            http,
            auth,
            url,
            timeout,
            session_id: Uuid::new_v4(),
        })
    }

    /// WSMan Create + Command + PSRP pool open. Creates the persistent
    /// shell, starts the (empty) command that carries the runspace pool,
    /// exchanges SESSION_CAPABILITY and INIT_RUNSPACEPOOL, and waits for the
    /// pool to report itself initialized.
    pub(crate) async fn open(self: &Arc<Self>) -> Result<Session> {
        let deadline = Instant::now() + self.timeout;
        let create = protocol::create_shell_envelope(&self.url, self.session_id);
        let response = self.post(create).await?;
        let shell_id = protocol::parse_create_response(&response)?;

        // The empty command is the runspace-pool carrier ([MS-PSRP] 3.1.4.1).
        let pool_pid = self.command(&shell_id, "").await?;
        let rpid = Uuid::new_v4();

        self.send_psrp_to(&shell_id, pool_pid, protocol::psrp_message(
            protocol::MT_SESSION_CAPABILITY,
            rpid,
            Uuid::nil(),
            &protocol::session_capability_payload(),
        ))
        .await?;

        // Wait for SESSION_CAPABILITY + RUNSPACEPOOL_STATE Opened.
        let mut defragmenter = protocol::Defragmenter::new();
        let mut protocol_version = "2.3".to_string();
        loop {
            if Instant::now() > deadline {
                return Err(soap_error("WinRM runspace pool open timed out waiting for Opened"));
            }
            let data = self.receive_raw(&shell_id, pool_pid, &mut defragmenter, rpid).await?;
            if let Some(theirs) = data.protocol_version.as_deref() {
                if theirs.starts_with("2.2") {
                    protocol_version = "2.2".to_string();
                }
            }
            match data.runspace_state {
                Some(protocol::RUNSPACE_OPENED) => break,
                Some(state) => {
                    return Err(soap_error(format!(
                        "WinRM runspace pool refused to open (state {state})"
                    )));
                }
                None if data.is_terminal() => {
                    return Err(soap_error("WinRM runspace pool open terminated early"));
                }
                None => {}
            }
        }

        self.send_psrp_to(&shell_id, pool_pid, protocol::psrp_message(
            protocol::MT_INIT_RUNSPACEPOOL,
            rpid,
            Uuid::nil(),
            &protocol::init_runspace_pool_payload(),
        ))
        .await?;

        // Wait for RUNSPACEPOOL_INIT_DATA acknowledging the init.
        loop {
            if Instant::now() > deadline {
                return Err(soap_error("WinRM runspace pool init timed out"));
            }
            let data = self.receive_raw(&shell_id, pool_pid, &mut defragmenter, rpid).await?;
            if data.pool_initialized {
                break;
            }
            if data.is_terminal() {
                return Err(soap_error("WinRM runspace pool init terminated early"));
            }
        }

        Ok(Session {
            shell_id,
            pool_pid,
            rpid,
            protocol_version,
            client: Arc::clone(self),
        })
    }

    /// WSMan Command: start a command in the shell and return its id.
    pub(crate) async fn command(&self, shell_id: &str, command: &str) -> Result<Uuid> {
        let envelope = protocol::command_envelope(&self.url, shell_id, command, self.session_id);
        let response = self.post(envelope).await?;
        protocol::parse_command_response(&response)
    }

    /// WSMan Receive on the pool command, filtered to one pipeline when
    /// `pid` is given (all pipeline traffic shares the pool command's
    /// streams).
    pub(crate) async fn receive(
        &self,
        session: &Session,
        defragmenter: &mut protocol::Defragmenter,
        pid: Uuid,
    ) -> Result<protocol::ReceiveData> {
        self.receive_filtered(session, defragmenter, Some(pid)).await
    }

    /// WSMan Receive during pool open: no pipeline filter yet.
    async fn receive_raw(
        &self,
        shell_id: &str,
        pool_pid: Uuid,
        defragmenter: &mut protocol::Defragmenter,
        rpid: Uuid,
    ) -> Result<protocol::ReceiveData> {
        let envelope = protocol::receive_envelope(&self.url, shell_id, pool_pid, self.session_id);
        let response = self.post(envelope).await?;
        protocol::parse_receive(&response, defragmenter, rpid, None)
    }

    async fn receive_filtered(
        &self,
        session: &Session,
        defragmenter: &mut protocol::Defragmenter,
        pid: Option<Uuid>,
    ) -> Result<protocol::ReceiveData> {
        let envelope = protocol::receive_envelope(
            &self.url,
            &session.shell_id,
            session.pool_pid,
            self.session_id,
        );
        let response = self.post(envelope).await?;
        protocol::parse_receive(&response, defragmenter, session.rpid, pid)
    }

    /// WSMan Signal on the pool command: terminates the currently running
    /// pipeline while the pool command itself survives. Fire-and-forget —
    /// the response never enters the ordered SSPI receive sequence, so a
    /// Signal can never corrupt an in-flight Receive (see `auth.rs`).
    pub(crate) async fn signal_for(&self, shell_id: &str, pool_pid: Uuid) -> Result<()> {
        let envelope = protocol::signal_envelope(&self.url, shell_id, pool_pid, self.session_id);
        self.post_without_response(envelope).await
    }

    /// WSMan Delete: close the persistent shell.
    pub(crate) async fn delete(&self, session: &Session) -> Result<()> {
        let envelope = protocol::delete_shell_envelope(&self.url, &session.shell_id, self.session_id);
        let response = self.post(envelope).await?;
        if let Some(fault) = protocol::parse_fault(&response) {
            return Err(soap_error(fault));
        }
        Ok(())
    }

    /// Send one PSRP message on the pool command's stdin stream.
    pub(crate) async fn send_psrp(&self, session: &Session, message: Vec<u8>) -> Result<()> {
        self.send_psrp_to(&session.shell_id, session.pool_pid, message).await
    }

    async fn send_psrp_to(&self, shell_id: &str, pool_pid: Uuid, message: Vec<u8>) -> Result<()> {
        use base64::Engine;
        let body = base64::engine::general_purpose::STANDARD.encode(&message);
        let envelope = protocol::send_envelope(&self.url, shell_id, pool_pid, &body, self.session_id);
        let response = self.post(envelope).await?;
        if let Some(fault) = protocol::parse_fault(&response) {
            return Err(soap_error(fault));
        }
        Ok(())
    }

    async fn post(&self, body: String) -> Result<String> {
        let response = self.auth.post(&self.http, &self.url, body).await?;
        if let Some(fault) = protocol::parse_fault(&response) {
            return Err(soap_error(fault));
        }
        Ok(response)
    }

    async fn post_without_response(&self, body: String) -> Result<()> {
        self.auth.post_without_response(&self.http, &self.url, body).await
    }
}
