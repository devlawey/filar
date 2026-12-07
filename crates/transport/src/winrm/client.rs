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
//!
//! Every request carries its own HTTP timeout. Receive additionally carries
//! a WSMan `OperationTimeout` no longer than [`MAX_RECEIVE_WAIT`] and the
//! caller's remaining budget, so the server answers (with fault
//! `2150858793` when idle) before the client-side timeout fires.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use filar_core::{CoreError, Result};
use uuid::Uuid;

use super::auth::{AuthSession, HttpReply, RequestTimeout};
use super::protocol;

/// Longest server-side wait of one Receive. A cancel does not wait for it
/// (#777): the run abandons the Receive and cleans up on a fresh client.
/// The cap keeps a quiet command polling, so its deadline is noticed.
pub(crate) const MAX_RECEIVE_WAIT: Duration = Duration::from_secs(20);
/// Client-side slack over the `OperationTimeout` before a Receive is
/// treated as a lost connection.
const RECEIVE_HTTP_GRACE: Duration = Duration::from_secs(15);
/// Bound for best-effort cleanup requests (Signal, Delete).
pub(crate) const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Smallest server-side Receive wait: an almost exhausted budget still
/// gets one real poll instead of an instant timeout.
const MIN_RECEIVE_WAIT: Duration = Duration::from_millis(500);

fn soap_error(message: impl Into<String>) -> CoreError {
    CoreError::Other(format!("WinRM request failed: {}", message.into()))
}

/// Deletes a freshly created shell if `open` is abandoned (error or a
/// dropped future) before the session takes ownership of it.
struct ShellCleanup {
    client: Arc<WsmanClient>,
    shell_id: Option<String>,
}

impl ShellCleanup {
    /// Ownership moved elsewhere (session established, or cleanup done).
    fn disarm(&mut self) {
        self.shell_id = None;
    }
}

impl Drop for ShellCleanup {
    fn drop(&mut self) {
        let Some(shell_id) = self.shell_id.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client.delete_shell(&shell_id).await;
        });
    }
}

/// Failure of [`WsmanClient::start_pipeline`]. `command_id` is the
/// server-assigned id when Command was accepted: the pipeline may exist on
/// the server even though dispatch failed.
#[derive(Debug)]
pub(crate) struct DispatchError {
    pub(crate) error: CoreError,
    pub(crate) command_id: Option<Uuid>,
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
    /// Set once the session may be out of sync with the server (a request
    /// was abandoned mid-flight, or cleanup after a failed dispatch is
    /// unconfirmed). A retired session is never reused.
    pub(crate) retired: Arc<std::sync::atomic::AtomicBool>,
    /// Held by a background Signal while it stops a command; the next
    /// command waits on it before reusing the session.
    pub(crate) stopping: Arc<tokio::sync::Mutex<()>>,
}

impl Session {
    /// Whether [`retired`](Self::retired) was set.
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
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
            // One session's requests are strictly sequential — Receive is
            // the only one in flight, and cleanup after a stop uses a client
            // of its own (#777) — so one idle connection is all a session
            // reuses. Keeping it to one also keeps the SSPI context on one
            // TCP connection, as pypsrp and pywinrm do, in case the server
            // binds it to the connection (unverified on a live host).
            .pool_max_idle_per_host(1)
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
        let response = self.post(create, RequestTimeout::Fixed(self.timeout)).await?;
        let shell_id = protocol::parse_create_response(&response)?;
        // From here the shell exists remotely: whatever happens to this
        // future, it is either handed to the Session or deleted.
        let mut cleanup = ShellCleanup {
            client: Arc::clone(self),
            shell_id: Some(shell_id.clone()),
        };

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
                let data = self
                    .receive_pool(&shell_id, &mut defragmenter, rpid, deadline)
                    .await?;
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
                // Best effort: a failed Delete must not replace the
                // negotiation error the caller needs to see.
                let _ = self.delete_shell(&shell_id).await;
                cleanup.disarm();
                return Err(error);
            }
        };

        cleanup.disarm();
        Ok(Session {
            shell_id,
            rpid,
            protocol_version,
            client: Arc::clone(self),
            retired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stopping: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Start one PowerShell pipeline: CREATE_PIPELINE goes to the wire as a
    /// CommandLine whose Arguments carry the first fragment; the remaining
    /// fragments follow over Send (pypsrp `PowerShell._invoke`). Returns the
    /// server-assigned WSMan command id, which selects the command on
    /// Send/Receive/Signal envelopes; `pid` is the client-chosen PSRP
    /// pipeline id embedded in CREATE_PIPELINE.
    ///
    /// Every request is bounded by the command's `deadline`. On failure the
    /// returned [`DispatchError`] carries the command id whenever Command was
    /// accepted, and a best-effort Signal has already been attempted for it.
    pub(crate) async fn start_pipeline(
        &self,
        session: &Session,
        pid: Uuid,
        create_pipeline: Vec<u8>,
        deadline: Instant,
    ) -> std::result::Result<Uuid, DispatchError> {
        let fragments = protocol::fragment_message(self.next_object_id(), &create_pipeline);
        let Some(first) = fragments.first() else {
            return Err(DispatchError {
                error: soap_error("CREATE_PIPELINE produced no fragments"),
                command_id: None,
            });
        };
        let first = base64::engine::general_purpose::STANDARD.encode(first);
        let envelope = protocol::command_line_envelope(
            &self.url,
            &session.shell_id,
            pid,
            &first,
            self.session_id,
        );
        let response = self
            .post(envelope, RequestTimeout::Deadline(deadline))
            .await
            .map_err(|error| DispatchError { error, command_id: None })?;
        // No fallback: without the server-assigned command id, Send/Receive/
        // Signal would target a client-made-up id while the real pipeline
        // runs unaddressed — fail the dispatch instead.
        let command_id = protocol::parse_command_response(&response)
            .map_err(|error| DispatchError { error, command_id: None })?;

        for packed in fragments.iter().skip(1) {
            let body = base64::engine::general_purpose::STANDARD.encode(packed);
            let send = protocol::send_envelope(
                &self.url,
                &session.shell_id,
                command_id,
                &body,
                self.session_id,
            );
            if let Err(error) = self.post(send, RequestTimeout::Deadline(deadline)).await {
                // Command already created this pipeline on the server;
                // without the remaining fragments it would dangle — try to
                // stop it. The caller retires the session either way, since
                // this Signal cannot be confirmed to have landed.
                let _ = self.signal_for(&session.shell_id, command_id).await;
                return Err(DispatchError {
                    error,
                    command_id: Some(command_id),
                });
            }
        }
        Ok(command_id)
    }

    /// WSMan Receive on the pool, before any pipeline exists (pool open).
    async fn receive_pool(
        &self,
        shell_id: &str,
        defragmenter: &mut protocol::Defragmenter,
        rpid: Uuid,
        deadline: Instant,
    ) -> Result<protocol::ReceiveData> {
        let wait = receive_wait(deadline);
        let envelope = protocol::receive_envelope(&self.url, shell_id, None, self.session_id, wait);
        let response = self.post_receive(envelope, wait).await?;
        protocol::parse_receive(&response, defragmenter, rpid, None, None)
    }

    /// POST one Receive envelope whose `OperationTimeout` is `wait`. A
    /// server-side operation timeout (fault `2150858793`, delivered as HTTP
    /// 500) is not an error: a quiet command simply produced nothing, so the
    /// caller gets an empty body and polls again while its own budget lasts.
    /// Authentication and transport errors propagate unchanged.
    async fn post_receive(&self, envelope: String, wait: Duration) -> Result<String> {
        let reply = self
            .auth
            .post(
                &self.http,
                &self.url,
                envelope,
                RequestTimeout::Fixed(wait + RECEIVE_HTTP_GRACE),
            )
            .await?;
        let response = reply_text(&reply)?;
        if let Some(code) = protocol::parse_fault_code(&response) {
            if code == protocol::WINRM_RECEIVE_TIMEOUT_FAULT {
                return Ok(String::new());
            }
        }
        check_reply(&reply, &response)?;
        Ok(response)
    }

    /// WSMan Receive for one pipeline: the envelope selects the command by
    /// its server-assigned WSMan command id, while the embedded PSRP messages
    /// are filtered by the client-chosen pipeline id (they are independent
    /// identifiers on the wire). The server-side wait never exceeds the time
    /// left until `deadline`.
    pub(crate) async fn receive(
        &self,
        session: &Session,
        defragmenter: &mut protocol::Defragmenter,
        command_id: Uuid,
        pipeline_pid: Uuid,
        deadline: Instant,
    ) -> Result<protocol::ReceiveData> {
        let wait = receive_wait(deadline);
        let envelope = protocol::receive_envelope(
            &self.url,
            &session.shell_id,
            Some(command_id),
            self.session_id,
            wait,
        );
        let response = self.post_receive(envelope, wait).await?;
        protocol::parse_receive(
            &response,
            defragmenter,
            session.rpid,
            Some(command_id),
            Some(pipeline_pid),
        )
    }

    /// WSMan Signal (terminate) on one pipeline; the pool shell survives.
    /// Goes through the ordinary authenticated path so a sealed response is
    /// decrypted in sequence (see `auth.rs`); on a sealed session it waits
    /// for an in-flight Receive, which [`MAX_RECEIVE_WAIT`] bounds.
    pub(crate) async fn signal_for(&self, shell_id: &str, command_id: Uuid) -> Result<()> {
        let envelope = protocol::signal_envelope(&self.url, shell_id, command_id, self.session_id);
        self.post(envelope, RequestTimeout::Fixed(CLEANUP_TIMEOUT)).await.map(|_| ())
    }

    /// WSMan Delete: close the persistent shell.
    pub(crate) async fn delete(&self, session: &Session) -> Result<()> {
        self.delete_shell(&session.shell_id).await
    }

    /// Delete one shell by id (also used for bounded cleanup of shells whose
    /// pool negotiation failed, and of retired sessions).
    pub(crate) async fn delete_shell(&self, shell_id: &str) -> Result<()> {
        let envelope = protocol::delete_shell_envelope(&self.url, shell_id, self.session_id);
        self.post(envelope, RequestTimeout::Fixed(CLEANUP_TIMEOUT)).await.map(|_| ())
    }

    /// POST one envelope; a SOAP fault (HTTP 500 or a fault body) is an
    /// error carrying the fault reason.
    async fn post(&self, body: String, timeout: RequestTimeout) -> Result<String> {
        let reply = self.auth.post(&self.http, &self.url, body, timeout).await?;
        let response = reply_text(&reply)?;
        check_reply(&reply, &response)?;
        Ok(response)
    }
}

/// Server-side wait for the next Receive: the remaining budget, capped.
fn receive_wait(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(MIN_RECEIVE_WAIT)
        .min(MAX_RECEIVE_WAIT)
}

fn reply_text(reply: &HttpReply) -> Result<String> {
    String::from_utf8(reply.body.clone())
        .map_err(|_| CoreError::Other("WinRM response is not valid UTF-8".into()))
}

/// Turn a fault body or a non-200 status into an error.
fn check_reply(reply: &HttpReply, response: &str) -> Result<()> {
    if let Some(fault) = protocol::parse_fault(response) {
        let fault = match protocol::parse_fault_code(response) {
            Some(code) => format!("{fault} (WSMan fault {code})"),
            None => fault,
        };
        return Err(soap_error(fault));
    }
    if !reply.is_success() {
        return Err(soap_error(format!(
            "HTTP {} without a SOAP fault body",
            reply.status
        )));
    }
    Ok(())
}
