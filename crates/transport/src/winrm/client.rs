//! WSMan client operations for the WinRM executor (#708).
//!
//! [`WsmanClient`] owns the HTTP plumbing (one reqwest client per target,
//! TLS verification always on, `ca_file` only adds a private root) and the
//! authenticated session. The WSMan operations map onto the PSRP session
//! lifecycle as implemented by pypsrp:
//!
//! - Create opens the persistent shell. The shell id IS the client-chosen
//!   runspace pool id, and the body carries `creationXml` — the base64 of the
//!   packed SESSION_CAPABILITY + INIT_RUNSPACEPOOL fragment that seeds the
//!   pool. There is no separate pool-carrying command.
//! - Command (CommandLine) starts one PowerShell pipeline: the first
//!   fragment of the CREATE_PIPELINE message rides in `rsp:Arguments`, the
//!   remaining fragments follow over Send.
//! - Receive polls the pipeline's stdout stream; Signal terminates one
//!   pipeline; Delete closes the shell.
//!
//! `parse_receive` filters strictly on the runspace pool id and the pipeline
//! id so concurrent traffic can never leak across pipelines.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use filar_core::{CoreError, Result};
use uuid::Uuid;

use super::auth::AuthSession;
use super::protocol;

fn soap_error(message: impl Into<String>) -> CoreError {
    CoreError::Other(format!("WinRM request failed: {}", message.into()))
}

/// A verified WinRM session: one persistent shell carrying one PSRP runspace
/// pool. The shell id equals the runspace pool id we chose at open.
#[derive(Debug, Clone)]
pub(crate) struct Session {
    pub(crate) shell_id: String,
    /// PSRP runspace pool id (client-chosen; also the shell id).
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
    /// PSRP fragment object id counter (pypsrp `Fragmenter.outgoing_counter`).
    object_counter: AtomicU64,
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
            .pool_max_idle_per_host(4)
            // Never follow redirects: a 307 to an http:// URL would resend
            // the POST body and the Authorization header in cleartext.
            .redirect(reqwest::redirect::Policy::none());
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
            object_counter: AtomicU64::new(1),
        })
    }

    fn next_object_id(&self) -> u64 {
        self.object_counter.fetch_add(1, Ordering::SeqCst)
    }

    /// WSMan Create carrying the PSRP `creationXml`, then the receive loop
    /// until the pool reports itself Opened (pypsrp `RunspacePool.open`).
    /// The client chooses the pool id — it is the shell id on the wire.
    pub(crate) async fn open(self: &Arc<Self>) -> Result<Session> {
        let deadline = Instant::now() + self.timeout;
        let rpid = Uuid::new_v4();

        // SESSION_CAPABILITY + INIT_RUNSPACEPOOL travel inside the Create
        // body as one packed fragment stream.
        let capability = protocol::psrp_message(
            protocol::MT_SESSION_CAPABILITY,
            rpid,
            Uuid::nil(),
            &protocol::session_capability_payload(),
        );
        let init = protocol::psrp_message(
            protocol::MT_INIT_RUNSPACEPOOL,
            rpid,
            Uuid::nil(),
            &protocol::init_runspace_pool_payload(),
        );
        // Each seed message gets its own object id (pypsrp allocates a
        // fresh outgoing_counter value per block; fragment ids restart at 0
        // per message under its object).
        let capability_id = self.next_object_id();
        let init_id = self.next_object_id();
        let fragments = protocol::fragment_messages(&[(capability_id, capability), (init_id, init)]);
        let mut creation = Vec::new();
        for packed in &fragments {
            creation.extend_from_slice(packed);
        }
        let creation_b64 = base64::engine::general_purpose::STANDARD.encode(&creation);

        let create = protocol::create_shell_envelope(
            &self.url,
            &rpid.to_string().to_uppercase(),
            &creation_b64,
            self.session_id,
        );
        let response = self.post(create).await?;
        let shell_id = protocol::parse_create_response(&response)?;

        // NEGOTIATION_SENT: receive until RUNSPACEPOOL_STATE Opened. The
        // server answers with SESSION_CAPABILITY (protocol version) and
        // RUNSPACEPOOL_STATE. A failure here must not leak the freshly
        // created shell: best-effort Delete, original error preserved.
        let negotiation = async {
            let mut defragmenter = protocol::Defragmenter::new();
            let mut protocol_version = protocol::PS_PROTOCOL_VERSION.to_string();
            loop {
                if Instant::now() > deadline {
                    return Err(soap_error("WinRM runspace pool open timed out waiting for Opened"));
                }
                let data = self.receive_pool(&shell_id, &mut defragmenter, rpid).await?;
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
            Ok(protocol_version)
        };
        let protocol_version = match negotiation.await {
            Ok(version) => version,
            Err(error) => {
                let _ = self.delete_shell(&shell_id).await;
                return Err(error);
            }
        };

        Ok(Session {
            shell_id,
            rpid,
            protocol_version,
            client: Arc::clone(self),
        })
    }

    /// Start one PowerShell pipeline: CREATE_PIPELINE goes to the wire as a
    /// CommandLine whose Arguments carry the first fragment; the remaining
    /// fragments follow over Send (pypsrp `PowerShell._invoke`). Returns the
    /// (server-assigned WSMan command id, client-chosen PSRP pipeline id)
    /// pair: the first selects the command on Receive/Signal envelopes, the
    /// second is the id embedded in PSRP messages of this pipeline.
    pub(crate) async fn start_pipeline(
        &self,
        session: &Session,
        create_pipeline: Vec<u8>,
    ) -> Result<(Uuid, Uuid)> {
        let pid = Uuid::new_v4();
        let fragments = protocol::fragment_message(self.next_object_id(), &create_pipeline);
        let first = base64::engine::general_purpose::STANDARD.encode(
            fragments.first().expect("fragment_message always emits at least one fragment"),
        );
        let envelope = protocol::command_line_envelope(
            &self.url,
            &session.shell_id,
            pid,
            &first,
            self.session_id,
        );
        let response = self.post(envelope).await?;
        // No fallback: without the server-assigned command id, Send/Receive/
        // Signal would target a client-made-up id while the real pipeline
        // runs unaddressed — fail the dispatch instead.
        let command_id = protocol::parse_command_response(&response)?;

        for packed in fragments.iter().skip(1) {
            let body = base64::engine::general_purpose::STANDARD.encode(packed);
            let send = protocol::send_envelope(
                &self.url,
                &session.shell_id,
                command_id,
                &body,
                self.session_id,
            );
            let response = match self.post(send).await {
                Ok(response) => response,
                Err(error) => {
                    // Command already created this pipeline on the server;
                    // without the remaining fragments it would dangle —
                    // stop it before reporting the error.
                    let _ = self.signal_for(&session.shell_id, command_id).await;
                    return Err(error);
                }
            };
            if let Some(fault) = protocol::parse_fault(&response) {
                let _ = self.signal_for(&session.shell_id, command_id).await;
                return Err(soap_error(fault));
            }
        }
        Ok((command_id, pid))
    }

    /// WSMan Receive on the pool, before any pipeline exists (pool open).
    async fn receive_pool(
        &self,
        shell_id: &str,
        defragmenter: &mut protocol::Defragmenter,
        rpid: Uuid,
    ) -> Result<protocol::ReceiveData> {
        let envelope = protocol::receive_envelope(&self.url, shell_id, None, self.session_id);
        let response = self.post_receive(envelope).await?;
        protocol::parse_receive(&response, defragmenter, rpid, None, None)
    }

    /// POST one Receive envelope. A server-side operation timeout
    /// (`2150858793` after the 60-second `OperationTimeout`) is not an
    /// error: a quiet command simply produced nothing, so the caller gets an
    /// empty `ReceiveData` and polls again while its own budget lasts.
    async fn post_receive(&self, envelope: String) -> Result<String> {
        let bytes = self
            .auth
            .post(&self.http, &self.url, envelope)
            .await
            .map_err(|error| soap_error(error.to_string()))?;
        let response = String::from_utf8(bytes)
            .map_err(|_| CoreError::Other("WinRM response is not valid UTF-8".into()))?;
        if let Some(code) = protocol::parse_fault_code(&response) {
            if code == protocol::WINRM_RECEIVE_TIMEOUT_FAULT {
                return Ok(String::new());
            }
            let reason = protocol::parse_fault(&response)
                .unwrap_or_else(|| format!("WSMan fault {code}"));
            return Err(soap_error(reason));
        }
        Ok(response)
    }

    /// WSMan Receive for one pipeline: the envelope selects the command by
    /// its server-assigned WSMan command id, while the embedded PSRP messages
    /// are filtered by the client-chosen pipeline id (they are independent
    /// identifiers on the wire).
    pub(crate) async fn receive(
        &self,
        session: &Session,
        defragmenter: &mut protocol::Defragmenter,
        command_id: Uuid,
        pipeline_pid: Uuid,
    ) -> Result<protocol::ReceiveData> {
        let envelope = protocol::receive_envelope(
            &self.url,
            &session.shell_id,
            Some(command_id),
            self.session_id,
        );
        let response = self.post_receive(envelope).await?;
        protocol::parse_receive(
            &response,
            defragmenter,
            session.rpid,
            Some(command_id),
            Some(pipeline_pid),
        )
    }

    /// WSMan Signal on one pipeline: terminates it while the pool shell
    /// survives. Fire-and-forget — the response never enters the ordered
    /// SSPI receive sequence, so a Signal can never corrupt an in-flight
    /// Receive (see `auth.rs`).
    pub(crate) async fn signal_for(&self, shell_id: &str, command_id: Uuid) -> Result<()> {
        let envelope = protocol::signal_envelope(&self.url, shell_id, command_id, self.session_id);
        self.post_without_response(envelope).await
    }

    /// WSMan Delete: close the persistent shell.
    pub(crate) async fn delete(&self, session: &Session) -> Result<()> {
        self.delete_shell(&session.shell_id).await
    }

    /// Delete one shell by id (also used for bounded cleanup of shells whose
    /// pool negotiation failed).
    async fn delete_shell(&self, shell_id: &str) -> Result<()> {
        let envelope = protocol::delete_shell_envelope(&self.url, shell_id, self.session_id);
        let response = self.post(envelope).await?;
        if let Some(fault) = protocol::parse_fault(&response) {
            return Err(soap_error(fault));
        }
        Ok(())
    }

    async fn post(&self, body: String) -> Result<String> {
        let bytes = self.auth.post(&self.http, &self.url, body).await?;
        let response = String::from_utf8(bytes)
            .map_err(|_| CoreError::Other("WinRM response is not valid UTF-8".into()))?;
        if let Some(fault) = protocol::parse_fault(&response) {
            return Err(soap_error(fault));
        }
        Ok(response)
    }

    async fn post_without_response(&self, body: String) -> Result<()> {
        self.auth.post_without_response(&self.http, &self.url, body).await
    }
}
