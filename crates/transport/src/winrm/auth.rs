//! HTTP authentication for the WinRM executor (#708).
//!
//! Two families:
//!
//! - **Basic** — only over verified HTTPS (the `WinrmTarget` validator in
//!   `filar-core` already rejects Basic over HTTP; this module re-checks so
//!   the invariant holds even for direct `WinrmExecutor` users). The
//!   password never appears in a URL, a log line, or an error string.
//! - **NTLM / Kerberos** — SSPI via the `sspi` crate with message sealing
//!   ([MS-WSMV] 3.1.4.5, `application/HTTP-SPNEGO-session-encrypted`) over
//!   plain HTTP. The package list is pinned per scheme, so Kerberos can
//!   never silently fall back to NTLM.
//!
//! One `AuthSession` carries one SSPI security context. All state is behind
//! a single async mutex: a normal request holds it for the full round trip,
//! which keeps the send/receive sequence numbers strictly ordered. A
//! cancellation Signal uses [`AuthSession::post_without_response`] so its
//! response never enters the ordered receive sequence — a Signal response
//! queued behind a long-running Receive would otherwise corrupt it, because
//! the two requests travel on independent HTTP connections whose response
//! order is not guaranteed.

use filar_core::{CoreError, Result};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use reqwest::StatusCode;
use sspi::network_client::NetworkProtocol;
use sspi::negotiate::{Negotiate, NegotiateConfig};
use sspi::{
    AuthIdentity, BufferType, ClientRequestFlags, CredentialUse, Credentials, DataRepresentation,
    EncryptionFlags, NetworkRequest, SecurityBuffer, SecurityStatus, Sspi, SspiImpl, Username,
};
use zeroize::Zeroizing;

/// Maximum authentication round trips before giving up.
const MAX_AUTH_LEGS: usize = 6;
/// Bound for error snippets copied into `CoreError` messages.
const MAX_ERROR_SNIPPET: usize = 4 * 1024;

const CONTENT_SOAP: &str = "application/soap+xml;charset=UTF-8";
const ENCRYPTED_PROTOCOL: &str = "application/HTTP-SPNEGO-session-encrypted";

fn auth_error(message: impl Into<String>) -> CoreError {
    CoreError::Other(format!("WinRM authentication failed: {}", message.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthScheme {
    Ntlm,
    Kerberos,
    Basic,
}

/// Authenticated HTTP session for one WinRM target.
pub(crate) struct AuthSession {
    scheme: AuthScheme,
    state: tokio::sync::Mutex<AuthState>,
}

struct AuthState {
    /// Basic scheme: username + password, kept only to build the header on
    /// each request. Both are zeroized on drop.
    basic: Option<BasicCredentials>,
    sspi: Option<SspiSession>,
}

struct BasicCredentials {
    header: Zeroizing<String>,
}

struct SspiSession {
    negotiate: Negotiate,
    credentials: <Negotiate as SspiImpl>::CredentialsHandle,
    target_name: String,
    established: bool,
    server_token: Option<Vec<u8>>,
    send_seq: u32,
    recv_seq: u32,
    security_trailer: usize,
}

impl AuthSession {
    /// Build a session. `password` is consumed and zeroized; `tls` must
    /// reflect the actual wire transport (Basic refuses to run without it).
    pub(crate) fn new(
        auth: filar_core::WinrmAuth,
        username: &str,
        password: Zeroizing<String>,
        target_host: &str,
        tls: bool,
    ) -> Result<Self> {
        let scheme = match auth {
            filar_core::WinrmAuth::Ntlm => AuthScheme::Ntlm,
            filar_core::WinrmAuth::Kerberos => AuthScheme::Kerberos,
            filar_core::WinrmAuth::Basic => AuthScheme::Basic,
        };
        if scheme == AuthScheme::Basic && !tls {
            return Err(CoreError::Config(
                "WinRM Basic authentication requires transport = \"https\"".into(),
            ));
        }
        let state = match scheme {
            AuthScheme::Basic => {
                use base64::Engine;
                let raw = Zeroizing::new(format!("{username}:{}", password.as_str()));
                let header = Zeroizing::new(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
                ));
                AuthState {
                    basic: Some(BasicCredentials { header }),
                    sspi: None,
                }
            }
            AuthScheme::Ntlm | AuthScheme::Kerberos => {
                let client_computer_name = "filar".to_string();
                let (protocol_config, package): (
                    Box<dyn sspi::negotiate::ProtocolConfig + Send>,
                    &'static str,
                ) = match scheme {
                    AuthScheme::Ntlm => (
                        Box::new(sspi::ntlm::NtlmConfig::new(client_computer_name.clone())),
                        "ntlm",
                    ),
                    AuthScheme::Kerberos => (
                        Box::new(sspi::KerberosConfig {
                            kdc_url: None,
                            client_computer_name: Some(client_computer_name.clone()),
                        }),
                        "kerberos",
                    ),
                    AuthScheme::Basic => return Err(auth_error("invalid Basic SSPI state")),
                };
                // Pin the package list: Negotiate must never downgrade
                // Kerberos to NTLM when the KDC is unreachable.
                let mut negotiate = Negotiate::new(NegotiateConfig {
                    protocol_config,
                    package_list: Some(package.to_string()),
                    client_computer_name,
                })
                .map_err(|error| auth_error(format!("cannot create SSPI context: {error}")))?;
                let identity = AuthIdentity {
                    username: Username::parse(username)
                        .map_err(|error| auth_error(format!("invalid WinRM username: {error}")))?,
                    // `sspi::Secret` zeroizes its contents on drop.
                    password: password.as_str().to_string().into(),
                };
                let acquire = negotiate
                    .acquire_credentials_handle()
                    .with_credential_use(CredentialUse::Outbound)
                    .with_auth_data(&Credentials::AuthIdentity(identity))
                    .execute(&mut negotiate)
                    .map_err(|error| auth_error(format!("cannot acquire SSPI credentials: {error}")))?;
                let credentials = acquire.credentials_handle;
                let target_name = format!("HTTP/{target_host}");
                AuthState {
                    basic: None,
                    sspi: Some(SspiSession {
                        negotiate,
                        credentials,
                        target_name,
                        established: false,
                        server_token: None,
                        send_seq: 0,
                        recv_seq: 0,
                        security_trailer: 0,
                    }),
                }
            }
        };
        Ok(Self {
            scheme,
            state: tokio::sync::Mutex::new(state),
        })
    }

    /// Execute one authenticated HTTP POST and return the (decrypted)
    /// response body. Holds the SSPI state lock for the whole exchange so
    /// send/receive sequence numbers stay strictly ordered.
    pub(crate) async fn post(&self, http: &reqwest::Client, url: &str, body: String) -> Result<String> {
        match self.scheme {
            AuthScheme::Basic => self.post_basic(http, url, body).await,
            AuthScheme::Ntlm | AuthScheme::Kerberos => self.post_sspi(http, url, body).await,
        }
    }

    async fn post_basic(&self, http: &reqwest::Client, url: &str, body: String) -> Result<String> {
        let state = self.state.lock().await;
        let credentials = state
            .basic
            .as_ref()
            .ok_or_else(|| auth_error("Basic credentials are not initialised"))?;
        let response = http
            .post(url)
            .header(AUTHORIZATION, credentials.header.as_str())
            .header(CONTENT_TYPE, CONTENT_SOAP)
            .body(body)
            .send()
            .await
            .map_err(|error| CoreError::ConnectionLost(format!("WinRM HTTP request failed: {}", error.without_url())))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| CoreError::Other(format!("WinRM response is not valid text: {error}")))?;
        match status {
            StatusCode::OK => Ok(text),
            StatusCode::UNAUTHORIZED => Err(CoreError::AccessDenied(
                "WinRM target rejected the credentials (HTTP 401)".into(),
            )),
            other => Err(CoreError::Other(format!(
                "WinRM HTTP {other}: {}",
                snippet(&text)
            ))),
        }
    }

    async fn post_sspi(&self, http: &reqwest::Client, url: &str, body: String) -> Result<String> {
        let mut state = self.state.lock().await;
        let sspi = state
            .sspi
            .as_mut()
            .ok_or_else(|| auth_error("SSPI session is not initialised"))?;

        let body = body;
        for _leg in 0..MAX_AUTH_LEGS {
            let established_before = sspi.established;
            let (token, sealed_request) = if established_before {
                (Vec::new(), true)
            } else {
                let (established, token) = sspi.step()?;
                (token, established)
            };

            let (content_type, wire_body) = if sealed_request {
                let sealed = sspi.seal(body.as_bytes())?;
                (sealed.content_type, sealed.body)
            } else {
                (CONTENT_SOAP.to_string(), body.clone().into_bytes())
            };

            let mut request = http
                .post(url)
                .header(CONTENT_TYPE, content_type)
                .body(wire_body);
            if !token.is_empty() {
                use base64::Engine;
                request = request.header(
                    AUTHORIZATION,
                    format!(
                        "Negotiate {}",
                        base64::engine::general_purpose::STANDARD.encode(&token)
                    ),
                );
            }

            let response = request.send().await.map_err(|error| {
                CoreError::ConnectionLost(format!("WinRM HTTP request failed: {}", error.without_url()))
            })?;
            let status = response.status();

            if status == StatusCode::UNAUTHORIZED {
                let challenge = extract_negotiate_token(response.headers()).ok_or_else(|| {
                    CoreError::AccessDenied(
                        "WinRM target requested authentication without a Negotiate challenge".into(),
                    )
                })?;
                if sspi.established {
                    // The server challenged an established context: the
                    // credentials were rejected or the session lapsed.
                    return Err(CoreError::AccessDenied(
                        "WinRM target rejected the Negotiate credentials (HTTP 401)".into(),
                    ));
                }
                sspi.server_token = Some(challenge);
                continue;
            }

            if status != StatusCode::OK {
                let text = response
                    .text()
                    .await
                    .unwrap_or_else(|error| format!("unreadable response: {error}"));
                return Err(CoreError::Other(format!(
                    "WinRM HTTP {status}: {}",
                    snippet(&text)
                )));
            }

            // HTTP 200. A Kerberos AP-REP rides in the WWW-Authenticate
            // header of the first authenticated response; process it before
            // touching the body so the context is complete for decryption.
            if !sspi.established {
                if let Some(ap_rep) = extract_negotiate_token(response.headers()) {
                    sspi.complete(ap_rep)?;
                }
            }

            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let bytes = response
                .bytes()
                .await
                .map_err(|error| CoreError::Other(format!("WinRM response body error: {error}")))?;

            if content_type.starts_with("multipart/encrypted") {
                let encrypted = parse_encrypted_body(&content_type, &bytes)?;
                let plain = sspi.decrypt(encrypted.trailer, encrypted.data)?;
                return String::from_utf8(plain)
                    .map_err(|_| CoreError::Other("WinRM decrypted response is not valid UTF-8".into()));
            }

            if established_before {
                // Once the context is established every server response
                // must be sealed; an unencrypted one is a downgrade attempt
                // or a broken middlebox. Refuse to silently continue.
                return Err(CoreError::Other(
                    "WinRM server returned an unencrypted response on an encrypted session"
                        .into(),
                ));
            }
            return String::from_utf8(bytes.to_vec())
                .map_err(|_| CoreError::Other("WinRM response is not valid UTF-8".into()));
        }

        Err(CoreError::AccessDenied(format!(
            "WinRM Negotiate authentication did not complete within {MAX_AUTH_LEGS} round trips"
        )))
    }

    /// Send a Signal (or any fire-and-forget request) without consuming its
    /// response from the ordered SSPI receive sequence.
    ///
    /// Cancellation must never queue behind a long-running Receive: the two
    /// requests travel on independent HTTP connections and the server's
    /// responses are not guaranteed to arrive in request order. Sealing
    /// still happens under the state lock (sequence numbers stay ordered on
    /// the send side); the response itself is read by a detached task with
    /// a hard timeout and discarded.
    pub(crate) async fn post_without_response(
        &self,
        http: &reqwest::Client,
        url: &str,
        body: String,
    ) -> Result<()> {
        match self.scheme {
            AuthScheme::Basic => {
                let state = self.state.lock().await;
                let credentials = state
                    .basic
                    .as_ref()
                    .ok_or_else(|| auth_error("Basic credentials are not initialised"))?;
                let request = http
                    .post(url)
                    .header(AUTHORIZATION, credentials.header.as_str())
                    .header(CONTENT_TYPE, CONTENT_SOAP)
                    .body(body)
                    .build()
                    .map_err(|error| {
                        CoreError::Other(format!("failed to build WinRM Signal request: {error}"))
                    })?;
                let http = http.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), http.execute(request))
                        .await;
                });
                Ok(())
            }
            AuthScheme::Ntlm | AuthScheme::Kerberos => {
                let mut state = self.state.lock().await;
                let sspi = state
                    .sspi
                    .as_mut()
                    .ok_or_else(|| auth_error("SSPI session is not initialised"))?;
                if !sspi.established {
                    // A Signal can only race a running command, and a
                    // running command implies an established context. If it
                    // is not established, the session is broken anyway.
                    return Err(CoreError::ConnectionLost(
                        "WinRM Signal requested before the security context was established".into(),
                    ));
                }
                let sealed = sspi.seal(body.as_bytes())?;
                let request = http
                    .post(url)
                    .header(CONTENT_TYPE, sealed.content_type)
                    .body(sealed.body)
                    .build()
                    .map_err(|error| {
                        CoreError::Other(format!("failed to build WinRM Signal request: {error}"))
                    })?;
                let http = http.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), http.execute(request))
                        .await;
                });
                Ok(())
            }
        }
    }
}

fn snippet(text: &str) -> String {
    let mut snippet: String = text.chars().take(MAX_ERROR_SNIPPET).collect();
    if text.len() > MAX_ERROR_SNIPPET {
        snippet.push_str("…");
    }
    snippet
}

fn extract_negotiate_token(headers: &reqwest::header::HeaderMap) -> Option<Vec<u8>> {
    use base64::Engine;
    let header = headers.get(WWW_AUTHENTICATE)?.to_str().ok()?;
    for part in header.split(',') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("Negotiate ") {
            if let Ok(token) = base64::engine::general_purpose::STANDARD.decode(value.trim()) {
                if !token.is_empty() {
                    return Some(token);
                }
            }
        }
    }
    None
}

struct EncryptedBody {
    trailer: Vec<u8>,
    data: Vec<u8>,
}

struct SealedRequest {
    content_type: String,
    body: Vec<u8>,
}

/// Parse a `multipart/encrypted` response into (trailer token, sealed data).
fn parse_encrypted_body(content_type: &str, body: &[u8]) -> Result<EncryptedBody> {
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .map(|value| value.trim().trim_matches('"').to_string())
        .ok_or_else(|| auth_error("encrypted response is missing the multipart boundary"))?;
    let marker = format!("--{boundary}");
    let text = String::from_utf8_lossy(body);
    let mut trailer = None;
    let mut data = None;
    for part in text.split(&marker) {
        let part = part.trim_matches(|c| c == '\r' || c == '\n');
        if part.is_empty() || part == "--" {
            continue;
        }
        let (head, payload) = part
            .split_once("\r\n\r\n")
            .ok_or_else(|| auth_error("malformed encrypted response part"))?;
        let payload = payload.trim_end_matches(|c| c == '\r' || c == '\n').as_bytes().to_vec();
        if head.contains("application/octet-stream") {
            data = Some(payload);
        } else if head.contains(ENCRYPTED_PROTOCOL) {
            trailer = Some(payload);
        }
    }
    Ok(EncryptedBody {
        trailer: trailer.ok_or_else(|| auth_error("encrypted response has no token part"))?,
        data: data.ok_or_else(|| auth_error("encrypted response has no data part"))?,
    })
}

impl SspiSession {
    /// Run one InitializeSecurityContext leg. Returns (established, token).
    /// Synchronous: the security context, the builder and the generator all
    /// borrow `self`, and the generator's boxed future is not `Send`, so the
    /// leg must complete inside one poll of the executor future.
    fn step(&mut self) -> Result<(bool, Vec<u8>)> {
        let SspiSession {
            negotiate,
            credentials,
            target_name,
            established,
            server_token,
            security_trailer,
            ..
        } = self;
        let mut output = SecurityBuffer::new(Vec::new(), BufferType::Token);
        let mut input = SecurityBuffer::new(server_token.take().unwrap_or_default(), BufferType::Token);
        let mut builder = negotiate
            .initialize_security_context()
            .with_credentials_handle(credentials)
            .with_context_requirements(
                ClientRequestFlags::CONFIDENTIALITY
                    | ClientRequestFlags::INTEGRITY
                    | ClientRequestFlags::ALLOCATE_MEMORY,
            )
            .with_target_data_representation(DataRepresentation::Native)
            .with_target_name(target_name)
            .with_input(std::slice::from_mut(&mut input))
            .with_output(std::slice::from_mut(&mut output));
        let mut generator = negotiate
            .initialize_security_context_impl(&mut builder)
            .map_err(|error| auth_error(format!("SSPI InitializeSecurityContext failed: {error}")))?;
        let result = generator
            .resolve_with_client(&SyncKdcClient)
            .map_err(|error| auth_error(format!("SSPI InitializeSecurityContext failed: {error}")))?;
        drop(generator);
        let token = output.buffer.clone();
        match result.status {
            SecurityStatus::ContinueNeeded => Ok((false, token)),
            SecurityStatus::Ok | SecurityStatus::CompleteNeeded | SecurityStatus::CompleteAndContinue => {
                *established = true;
                let sizes = negotiate
                    .query_context_sizes()
                    .map_err(|error| auth_error(format!("SSPI query_context_sizes failed: {error}")))?;
                *security_trailer = sizes.security_trailer as usize;
                Ok((true, token))
            }
            other => Err(auth_error(format!(
                "SSPI InitializeSecurityContext returned {other:?}"
            ))),
        }
    }

    /// Process the server's final token (Kerberos AP-REP) and complete the
    /// context.
    fn complete(&mut self, token: Vec<u8>) -> Result<()> {
        let mut buffer = SecurityBuffer::new(token, BufferType::Token);
        let status = self
            .negotiate
            .complete_auth_token(std::slice::from_mut(&mut buffer))
            .map_err(|error| auth_error(format!("SSPI CompleteAuthToken failed: {error}")))?;
        match status {
            SecurityStatus::Ok | SecurityStatus::CompleteNeeded => {
                self.established = true;
                let sizes = self
                    .negotiate
                    .query_context_sizes()
                    .map_err(|error| auth_error(format!("SSPI query_context_sizes failed: {error}")))?;
                self.security_trailer = sizes.security_trailer as usize;
                Ok(())
            }
            other => Err(auth_error(format!("SSPI CompleteAuthToken returned {other:?}"))),
        }
    }

    /// Seal a request body ([MS-WSMV] 3.1.4.5 multipart/encrypted).
    fn seal(&mut self, body: &[u8]) -> Result<SealedRequest> {
        use base64::Engine;
        let boundary = format!("uuid_{}", uuid::Uuid::new_v4());
        let mut trailer = SecurityBuffer::new(vec![0u8; self.security_trailer], BufferType::Token);
        let mut data = SecurityBuffer::new(body.to_vec(), BufferType::Data);
        {
            let trailer_ref = sspi::SecurityBufferRef::token_buf(&mut trailer.buffer[..]);
            let data_ref = sspi::SecurityBufferRef::data_buf(&mut data.buffer[..]);
            self.negotiate
                .encrypt_message(
                    EncryptionFlags::empty(),
                    &mut [trailer_ref, data_ref],
                    self.send_seq,
                )
                .map_err(|error| auth_error(format!("SSPI EncryptMessage failed: {error}")))?;
        }
        self.send_seq += 1;
        let trailer_b64 = base64::engine::general_purpose::STANDARD.encode(&trailer.buffer);
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&data.buffer);
        let text = format!(
            "--{boundary}\r\n\
             Content-Type: {ENCRYPTED_PROTOCOL}\r\n\
             OriginalContent: type={CONTENT_SOAP};Length={len}\r\n\
             \r\n\
             {trailer_b64}\r\n\
             --{boundary}\r\n\
             Content-Type: application/octet-stream\r\n\
             \r\n\
             {data_b64}\r\n\
             --{boundary}--\r\n",
            len = body.len(),
        );
        Ok(SealedRequest {
            content_type: format!("multipart/encrypted;protocol=\"{ENCRYPTED_PROTOCOL}\";boundary=\"{boundary}\""),
            body: text.into_bytes(),
        })
    }

    /// Decrypt a sealed response body.
    fn decrypt(&mut self, trailer: Vec<u8>, data: Vec<u8>) -> Result<Vec<u8>> {
        let mut trailer = SecurityBuffer::new(trailer, BufferType::Token);
        let mut data = SecurityBuffer::new(data, BufferType::Data);
        {
            let trailer_ref = sspi::SecurityBufferRef::token_buf(&mut trailer.buffer[..]);
            let data_ref = sspi::SecurityBufferRef::data_buf(&mut data.buffer[..]);
            self.negotiate
                .decrypt_message(&mut [trailer_ref, data_ref], self.recv_seq)
                .map_err(|error| auth_error(format!("SSPI DecryptMessage failed: {error}")))?;
        }
        self.recv_seq += 1;
        Ok(data.buffer)
    }
}

/// Synchronous KDC transport for the sspi generator: raw Kerberos over
/// TCP/UDP ([RFC 4120] 7.2.2 framing).
///
/// The generator API only exposes non-`Send` futures, which cannot cross an
/// `.await` inside the `Send` executor future; the sync `resolve_with_client`
/// path keeps the whole leg in one poll. Kerberos legs run at session setup
/// only, and every socket here has a timeout, so the brief blocking does not
/// stall the runtime (NTLM performs no network I/O at all).
#[derive(Debug, Clone, Copy)]
struct SyncKdcClient;

impl sspi::network_client::NetworkClient for SyncKdcClient {
    fn send(&self, request: &NetworkRequest) -> sspi::Result<Vec<u8>> {
        match request.protocol {
            NetworkProtocol::Tcp => kdc_tcp(request),
            NetworkProtocol::Udp => kdc_udp(request),
            NetworkProtocol::Http | NetworkProtocol::Https => Err(sspi::Error::new(
                sspi::ErrorKind::UnsupportedFunction,
                "KKDCP (Kerberos over HTTP) is not supported by the WinRM transport yet",
            )),
        }
    }
}

const KDC_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn kdc_address(request: &NetworkRequest) -> sspi::Result<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let host = request
        .url
        .host_str()
        .ok_or_else(|| sspi::Error::new(sspi::ErrorKind::InternalError, "KDC URL has no host"))?;
    let port = request.url.port().unwrap_or(88);
    (host, port)
        .to_socket_addrs()
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC resolve failed: {error}")))?
        .next()
        .ok_or_else(|| sspi::Error::new(sspi::ErrorKind::InternalError, "KDC address is empty"))
}

fn kdc_tcp(request: &NetworkRequest) -> sspi::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let addr = kdc_address(request)?;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, KDC_IO_TIMEOUT)
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC TCP connect failed: {error}")))?;
    stream
        .set_read_timeout(Some(KDC_IO_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(KDC_IO_TIMEOUT)))
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC TCP timeout setup failed: {error}")))?;
    stream
        .write_all(&request.data)
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC TCP write failed: {error}")))?;
    let mut len = [0u8; 4];
    stream
        .read_exact(&mut len)
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC TCP read failed: {error}")))?;
    let total = u32::from_be_bytes(len) as usize;
    if total > 1024 * 1024 {
        return Err(sspi::Error::new(
            sspi::ErrorKind::InternalError,
            "KDC TCP response exceeds 1 MiB",
        ));
    }
    let mut reply = Vec::with_capacity(total + 4);
    reply.extend_from_slice(&len);
    let mut rest = vec![0u8; total];
    stream
        .read_exact(&mut rest)
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC TCP read failed: {error}")))?;
    reply.extend_from_slice(&rest);
    Ok(reply)
}

fn kdc_udp(request: &NetworkRequest) -> sspi::Result<Vec<u8>> {
    let addr = kdc_address(request)?;
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("UDP bind failed: {error}")))?;
    socket
        .set_read_timeout(Some(KDC_IO_TIMEOUT))
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("UDP timeout setup failed: {error}")))?;
    socket
        .send_to(&request.data, addr)
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC UDP send failed: {error}")))?;
    let mut buf = vec![0u8; 0xbb80]; // 48 000 bytes: default maximum token len
    let received = socket
        .recv(&mut buf)
        .map_err(|error| sspi::Error::new(sspi::ErrorKind::InternalError, format!("KDC UDP recv failed: {error}")))?;
    let mut reply = Vec::with_capacity(received + 4);
    reply.extend_from_slice(&(received as u32).to_be_bytes());
    reply.extend_from_slice(&buf[..received]);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_requires_tls() {
        let result = AuthSession::new(
            filar_core::WinrmAuth::Basic,
            "user",
            Zeroizing::new("secret".to_string()),
            "host",
            false,
        );
        assert!(result.is_err());
        let message = result.err().unwrap().to_string();
        assert!(message.contains("https"), "{message}");
    }

    #[test]
    fn basic_builds_authorization_header() {
        let session = AuthSession::new(
            filar_core::WinrmAuth::Basic,
            "user",
            Zeroizing::new("secret".to_string()),
            "host",
            true,
        )
        .expect("basic over tls");
        let state = session.state.blocking_lock();
        let header = &state.basic.as_ref().unwrap().header;
        assert!(header.starts_with("Basic "));
        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(header.trim_start_matches("Basic "))
            .unwrap();
        assert_eq!(decoded, b"user:secret");
    }

    #[test]
    fn parses_encrypted_multipart() {
        let content_type =
            "multipart/encrypted;protocol=\"application/HTTP-SPNEGO-session-encrypted\";boundary=\"abc\"";
        let body = b"--abc\r\n\
            Content-Type: application/HTTP-SPNEGO-session-encrypted\r\n\
            OriginalContent: type=application/soap+xml;charset=UTF-8;Length=5\r\n\r\n\
            TRAILER==\r\n\
            --abc\r\nContent-Type: application/octet-stream\r\n\r\n\
            SEALED-DATA\r\n--abc--\r\n";
        let parsed = parse_encrypted_body(content_type, body).unwrap();
        assert_eq!(parsed.trailer, b"TRAILER==");
        assert_eq!(parsed.data, b"SEALED-DATA");
    }
}
