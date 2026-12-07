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
//! One `AuthSession` carries one SSPI security context behind an async
//! mutex. A sealed request holds it for the full round trip, including the
//! decryption of the response: every sealed response advances the receive
//! sequence (for NTLM, the RC4 keystream), so no response — a Signal's
//! included — may be dropped undecrypted. A cancellation therefore never
//! sends its Signal through the session's context (#777): the run abandons
//! its Receive, the session is retired, and Signal and Delete go over a new
//! `AuthSession` on a connection of their own.
//!
//! Basic carries no per-session state: its requests never take the mutex,
//! so a Signal over Basic goes out while a Receive is still pending.
//!
//! HTTP 500 is not an authentication failure: WSMan reports SOAP faults
//! (including the benign Receive operation timeout) with status 500, so the
//! body is returned — decrypted on sealed sessions — for the caller to parse.

use filar_core::{CoreError, Result};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use reqwest::StatusCode;
use std::time::{Duration, Instant};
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
    /// Basic scheme: the prebuilt `Authorization` header (zeroized on drop).
    /// Immutable, so Basic requests never contend for `sspi`.
    basic: Option<Zeroizing<String>>,
    /// NTLM / Kerberos security context; `None` for Basic.
    sspi: Option<tokio::sync::Mutex<SspiSession>>,
}

/// One HTTP reply the WSMan layer must look at: 200 (success) or 500 (SOAP
/// fault). The body is already decrypted on sealed sessions.
#[derive(Debug)]
pub(crate) struct HttpReply {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

impl HttpReply {
    /// True for HTTP 200.
    pub(crate) fn is_success(&self) -> bool {
        self.status == StatusCode::OK
    }
}

/// How long one request may take. Resolved only once the request is about
/// to be sent — after any wait for the SSPI context — so time spent queued
/// behind another request is charged correctly.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RequestTimeout {
    /// Bounded by a command's absolute deadline, queueing included: an
    /// expired budget refuses to send at all.
    Deadline(Instant),
    /// A fixed allowance that starts when the request is sent.
    Fixed(Duration),
}

impl RequestTimeout {
    fn resolve(self) -> Result<Duration> {
        match self {
            RequestTimeout::Fixed(duration) => Ok(duration),
            RequestTimeout::Deadline(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    Err(CoreError::Other(
                        "WinRM command budget expired before the request was sent".into(),
                    ))
                } else {
                    Ok(left)
                }
            }
        }
    }
}

/// Statuses whose body carries a WSMan envelope.
fn is_envelope_status(status: StatusCode) -> bool {
    status == StatusCode::OK || status == StatusCode::INTERNAL_SERVER_ERROR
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
        let (basic, sspi) = match scheme {
            AuthScheme::Basic => {
                use base64::Engine;
                let raw = Zeroizing::new(format!("{username}:{}", password.as_str()));
                let header = Zeroizing::new(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
                ));
                (Some(header), None)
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
                let session = SspiSession {
                    negotiate,
                    credentials,
                    target_name,
                    established: false,
                    server_token: None,
                    send_seq: 0,
                    recv_seq: 0,
                    security_trailer: 0,
                };
                (None, Some(tokio::sync::Mutex::new(session)))
            }
        };
        Ok(Self { scheme, basic, sspi })
    }

    /// Execute one authenticated HTTP POST with a per-request `timeout` and
    /// return the reply when it carries a WSMan envelope (HTTP 200 or a 500
    /// SOAP fault, decrypted on sealed sessions). Authentication rejection
    /// is `AccessDenied`, transport failure `ConnectionLost`.
    pub(crate) async fn post(
        &self,
        http: &reqwest::Client,
        url: &str,
        body: String,
        timeout: RequestTimeout,
    ) -> Result<HttpReply> {
        match self.scheme {
            AuthScheme::Basic => self.post_basic(http, url, body, timeout).await,
            AuthScheme::Ntlm | AuthScheme::Kerberos => self.post_sspi(http, url, body, timeout).await,
        }
    }

    async fn post_basic(
        &self,
        http: &reqwest::Client,
        url: &str,
        body: String,
        timeout: RequestTimeout,
    ) -> Result<HttpReply> {
        let timeout = timeout.resolve()?;
        // No lock: the header is immutable, so a Signal never waits behind
        // a pending Receive on Basic.
        let header = self
            .basic
            .as_ref()
            .ok_or_else(|| auth_error("Basic credentials are not initialised"))?;
        let response = http
            .post(url)
            .timeout(timeout)
            .header(AUTHORIZATION, header.as_str())
            .header(CONTENT_TYPE, CONTENT_SOAP)
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(transport_error)?;
        match status {
            status if is_envelope_status(status) => Ok(HttpReply {
                status,
                body: bytes.to_vec(),
            }),
            StatusCode::UNAUTHORIZED => Err(CoreError::AccessDenied(
                "WinRM target rejected the credentials (HTTP 401)".into(),
            )),
            other => Err(CoreError::Other(format!(
                "WinRM HTTP {other}: {}",
                snippet(&String::from_utf8_lossy(&bytes))
            ))),
        }
    }

    async fn post_sspi(
        &self,
        http: &reqwest::Client,
        url: &str,
        body: String,
        timeout: RequestTimeout,
    ) -> Result<HttpReply> {
        let mut sspi = self
            .sspi
            .as_ref()
            .ok_or_else(|| auth_error("SSPI session is not initialised"))?
            .lock()
            .await;
        // Resolved after the lock: an expired command must not be sealed
        // and sent just because it queued behind a Signal.
        let timeout = timeout.resolve()?;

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
                .timeout(timeout)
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

            let response = request.send().await.map_err(transport_error)?;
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

            if !is_envelope_status(status) {
                let text = response
                    .text()
                    .await
                    .unwrap_or_else(|error| format!("unreadable response: {error}"));
                return Err(CoreError::Other(format!(
                    "WinRM HTTP {status}: {}",
                    snippet(&text)
                )));
            }

            // HTTP 200/500. A Kerberos AP-REP rides in the WWW-Authenticate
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
            let bytes = response.bytes().await.map_err(transport_error)?;
            let encrypted = content_type.starts_with("multipart/encrypted");
            check_response_protection(
                sealed_request || established_before,
                sspi.established,
                encrypted,
            )?;

            if encrypted {
                let parts = parse_encrypted_body(&content_type, &bytes)?;
                let mut plain = Vec::new();
                for part in parts {
                    let decrypted = sspi.decrypt(part.trailer, part.data)?;
                    if decrypted.len() != part.expected_length {
                        return Err(auth_error(format!(
                            "WinRM decrypted length {} does not match the expected {}",
                            decrypted.len(),
                            part.expected_length
                        )));
                    }
                    plain.extend_from_slice(&decrypted);
                }
                return Ok(HttpReply { status, body: plain });
            }
            return Ok(HttpReply {
                status,
                body: bytes.to_vec(),
            });
        }

        Err(CoreError::AccessDenied(format!(
            "WinRM Negotiate authentication did not complete within {MAX_AUTH_LEGS} round trips"
        )))
    }
}

/// Decide whether a 200/500 reply may be used given how the request was
/// protected. A sealed request (or an established session) demands a sealed
/// response — a cleartext one is a downgrade or a broken middlebox. A reply
/// that leaves the handshake incomplete (`ContinueNeeded` and no final
/// Negotiate token) is never handed to the SOAP parser either.
fn check_response_protection(sealed: bool, established: bool, encrypted: bool) -> Result<()> {
    if !established {
        return Err(auth_error(
            "server answered before the Negotiate handshake completed",
        ));
    }
    if sealed && !encrypted {
        return Err(CoreError::Other(
            "WinRM server returned an unencrypted response on an encrypted session".into(),
        ));
    }
    Ok(())
}

/// Map a reqwest failure to a typed transport error, never echoing the URL.
fn transport_error(error: reqwest::Error) -> CoreError {
    CoreError::ConnectionLost(format!("WinRM HTTP request failed: {}", error.without_url()))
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

/// One encrypted part of a `multipart/encrypted` body: the sealed trailer
/// token, the ciphertext, and the `OriginalContent` length the decrypted
/// plaintext must match ([MS-WSMV] 3.1.4.5, pypsrp `unwrap_message`).
struct EncryptedPart {
    expected_length: usize,
    trailer: Vec<u8>,
    data: Vec<u8>,
}

struct SealedRequest {
    content_type: String,
    body: Vec<u8>,
}

/// Split `body` on every occurrence of `needle`.
fn split_bytes<'a>(body: &'a [u8], needle: &[u8]) -> Vec<&'a [u8]> {
    let mut chunks = Vec::new();
    let mut rest = body;
    while let Some(position) = rest
        .windows(needle.len())
        .position(|window| window == needle)
    {
        chunks.push(&rest[..position]);
        rest = &rest[position + needle.len()..];
    }
    chunks.push(rest);
    chunks
}

/// Parse a `multipart/encrypted` response body into its encrypted parts.
/// Each part carries one binary blob: `u32le` encrypted-header length, the
/// encrypted header, then the ciphertext — base64 is never involved.
fn parse_encrypted_body(content_type: &str, body: &[u8]) -> Result<Vec<EncryptedPart>> {
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .map(|value| value.trim().trim_matches('"').to_string())
        .ok_or_else(|| auth_error("encrypted response is missing the multipart boundary"))?;
    let marker = format!("--{boundary}").into_bytes();
    let chunks = split_bytes(body, &marker);
    let mut parts = Vec::new();
    // Chunks alternate header/payload after the preamble; a trailing "--\r\n"
    // closing chunk (when present) is never part of a pair.
    let mut index = 1usize;
    while index + 1 < chunks.len() {
        let header_block = chunks[index];
        let payload = chunks[index + 1];
        index += 2;
        let header_text = String::from_utf8_lossy(header_block);
        if !header_text.contains(ENCRYPTED_PROTOCOL) {
            continue;
        }
        let expected_length = header_text
            .split("Length=")
            .nth(1)
            .and_then(|value| value.trim().parse::<usize>().ok())
            .ok_or_else(|| auth_error("encrypted response part has no OriginalContent length"))?;
        let mut payload = payload;
        // No trailing-delimiter strip here: the closing `--boundary--\r\n`
        // lands in its own split chunk and never reaches `payload`, so
        // stripping a `--\r\n` suffix would eat genuine ciphertext bytes
        // whenever they happen to end with 2D 2D 0D 0A.
        if let Some(rest) = payload.strip_prefix(b"\r\n") {
            payload = rest;
        }
        const OCTET_STREAM: &[u8] = b"\tContent-Type: application/octet-stream\r\n";
        let wrapped = payload
            .strip_prefix(OCTET_STREAM)
            .ok_or_else(|| auth_error("encrypted response part has no octet-stream payload"))?;
        if wrapped.len() < 4 {
            return Err(auth_error("encrypted response blob is shorter than the header length"));
        }
        let trailer_len = i32::from_le_bytes(wrapped[..4].try_into().expect("4 bytes"));
        if trailer_len < 0 || wrapped.len() < 4 + trailer_len as usize {
            return Err(auth_error("encrypted response blob header length is invalid"));
        }
        let trailer_len = trailer_len as usize;
        parts.push(EncryptedPart {
            expected_length,
            trailer: wrapped[4..4 + trailer_len].to_vec(),
            data: wrapped[4 + trailer_len..].to_vec(),
        });
    }
    if parts.is_empty() {
        return Err(auth_error("encrypted response carries no encrypted parts"));
    }
    Ok(parts)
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

    /// Seal a request body ([MS-WSMV] 3.1.4.5 multipart/encrypted, pypsrp
    /// `wrap_message`): the octet-stream part is ONE binary blob —
    /// `u32le` encrypted-header length, the encrypted header, then the
    /// ciphertext — and `OriginalContent` Length counts padding.
    fn seal(&mut self, body: &[u8]) -> Result<SealedRequest> {
        // [MS-WSMV] 3.1.4.5 fixes the boundary for this profile; pypsrp
        // sends exactly this value (encryption.py MIME_BOUNDARY). Parsing
        // stays dynamic — the response boundary is read from its
        // Content-Type header.
        let boundary = "Encrypted Boundary";
        let mut trailer = SecurityBuffer::new(vec![0u8; self.security_trailer], BufferType::Token);
        let mut data = SecurityBuffer::new(body.to_vec(), BufferType::Data);
        let mut buffers = vec![
            sspi::SecurityBufferRef::token_buf(&mut trailer.buffer[..]),
            sspi::SecurityBufferRef::data_buf(&mut data.buffer[..]),
        ];
        self.negotiate
            .encrypt_message(EncryptionFlags::empty(), &mut buffers, self.send_seq)
            .map_err(|error| auth_error(format!("SSPI EncryptMessage failed: {error}")))?;
        self.send_seq += 1;
        // Read the sealed bytes back from the buffer views: the SSPI layer
        // records the exact (possibly padded) lengths there.
        let sealed_trailer = sspi::SecurityBufferRef::find_buffer(&buffers, BufferType::Token)
            .map_err(|error| auth_error(format!("SSPI EncryptMessage gave no Token buffer: {error}")))?
            .data()
            .to_vec();
        let sealed_data = sspi::SecurityBufferRef::find_buffer(&buffers, BufferType::Data)
            .map_err(|error| auth_error(format!("SSPI EncryptMessage gave no Data buffer: {error}")))?
            .data()
            .to_vec();
        // OriginalContent Length = len(message) + padding.
        let content_length = sealed_data.len();
        let mut wrapped = Vec::with_capacity(4 + sealed_trailer.len() + sealed_data.len());
        wrapped.extend_from_slice(&(sealed_trailer.len() as u32).to_le_bytes());
        wrapped.extend_from_slice(&sealed_trailer);
        wrapped.extend_from_slice(&sealed_data);
        // Exactly one CRLF terminates the octet-stream line; the binary
        // blob follows immediately (pypsrp `_wrap_message`).
        let mut text = format!(
            "--{boundary}\r\n\
             \tContent-Type: {ENCRYPTED_PROTOCOL}\r\n\
             \tOriginalContent: type={CONTENT_SOAP};Length={content_length}\r\n\
             --{boundary}\r\n\
             \tContent-Type: application/octet-stream\r\n"
        )
        .into_bytes();
        text.extend_from_slice(&wrapped);
        text.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        Ok(SealedRequest {
            content_type: format!("multipart/encrypted;protocol=\"{ENCRYPTED_PROTOCOL}\";boundary=\"{boundary}\""),
            body: text,
        })
    }

    /// Decrypt a sealed response part. The plaintext length is read back
    /// from the still-alive buffer view: the SSPI layer may shrink it
    /// (e.g. stripped padding), and the backing Vec would keep stale tail
    /// bytes otherwise.
    fn decrypt(&mut self, trailer: Vec<u8>, data: Vec<u8>) -> Result<Vec<u8>> {
        let mut trailer = SecurityBuffer::new(trailer, BufferType::Token);
        let mut data = SecurityBuffer::new(data, BufferType::Data);
        let mut buffers = vec![
            sspi::SecurityBufferRef::token_buf(&mut trailer.buffer[..]),
            sspi::SecurityBufferRef::data_buf(&mut data.buffer[..]),
        ];
        self.negotiate
            .decrypt_message(&mut buffers, self.recv_seq)
            .map_err(|error| auth_error(format!("SSPI DecryptMessage failed: {error}")))?;
        self.recv_seq += 1;
        let plain = sspi::SecurityBufferRef::find_buffer(&buffers, BufferType::Data)
            .map_err(|error| auth_error(format!("SSPI DecryptMessage gave no Data buffer: {error}")))?
            .data()
            .to_vec();
        Ok(plain)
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
        let header = session.basic.as_ref().unwrap();
        assert!(header.starts_with("Basic "));
        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(header.trim_start_matches("Basic "))
            .unwrap();
        assert_eq!(decoded, b"user:secret");
    }

    #[test]
    fn incomplete_handshake_or_cleartext_on_sealed_session_is_refused() {
        // ContinueNeeded and no final token: never parse the body (T16).
        assert!(check_response_protection(false, false, false).is_err());
        assert!(check_response_protection(false, false, true).is_err());
        // A sealed request demands a sealed response.
        assert!(check_response_protection(true, true, false).is_err());
        assert!(check_response_protection(true, true, true).is_ok());
        // Unsealed first leg completed by the AP-REP (Kerberos).
        assert!(check_response_protection(false, true, false).is_ok());
    }

    #[test]
    fn expired_deadline_refuses_to_send() {
        let expired = RequestTimeout::Deadline(Instant::now() - Duration::from_millis(1));
        assert!(expired.resolve().is_err());
        let fixed = RequestTimeout::Fixed(Duration::from_secs(3));
        assert_eq!(fixed.resolve().unwrap(), Duration::from_secs(3));
        let left = RequestTimeout::Deadline(Instant::now() + Duration::from_secs(5))
            .resolve()
            .unwrap();
        assert!(left <= Duration::from_secs(5) && left > Duration::from_secs(4));
    }

    #[test]
    fn parses_encrypted_multipart() {
        let content_type =
            "multipart/encrypted;protocol=\"application/HTTP-SPNEGO-session-encrypted\";boundary=\"abc\"";
        // The octet-stream part is ONE binary blob: u32le trailer length,
        // trailer, ciphertext — no base64.
        let mut blob = Vec::new();
        blob.extend_from_slice(&7u32.to_le_bytes());
        blob.extend_from_slice(b"TRAILER");
        blob.extend_from_slice(b"SEALED-DATA");
        let mut body = b"--abc\r\n\
            \tContent-Type: application/HTTP-SPNEGO-session-encrypted\r\n\
            \tOriginalContent: type=application/soap+xml;charset=UTF-8;Length=10\r\n\
            --abc\r\n\tContent-Type: application/octet-stream\r\n"
            .to_vec();
        // The binary blob is immediately followed by the closing delimiter
        // (pypsrp `wrap_message` appends it without a separator).
        body.extend_from_slice(&blob);
        body.extend_from_slice(b"--abc--\r\n");
        let parsed = parse_encrypted_body(content_type, &body).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].expected_length, 10);
        assert_eq!(parsed[0].trailer, b"TRAILER");
        assert_eq!(parsed[0].data, b"SEALED-DATA");
    }
}
