//! Mock-server tests for the WinRM executor (#708).
//!
//! A self-signed TLS WSMan server answers just enough of the protocol to
//! exercise the real client end to end, following the pypsrp wire formats:
//! Create carrying the PSRP `creationXml` (pool seed), CommandLine with the
//! CREATE_PIPELINE first fragment in `rsp:Arguments`, Receive with PSRP
//! output/error/state, Signal, Delete. The five required scenarios are:
//! success (stdout/stderr/exit/cwd/streaming/close), authentication
//! failure, timeout, cancel, and certificate rejection. A real Windows
//! roundtrip stays a manually-run `#[ignore]`d test.

use std::io::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use filar_core::{EnvSecretProvider, WinrmAuth, WinrmPasswordSource, WinrmTarget, WinrmTransport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls;
use tokio_rustls::TlsAcceptor;

use crate::{CommandExecutor, StreamEvent, WinrmExecutor};

use super::protocol;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Success,
    AuthFailure,
    Timeout,
    Cancel,
}

#[derive(Debug, Default)]
struct Counters {
    create: AtomicUsize,
    command: AtomicUsize,
    send: AtomicUsize,
    receive: AtomicUsize,
    signal: AtomicUsize,
    delete: AtomicUsize,
}

/// Mutable mock state shared across connections.
#[derive(Debug)]
struct Shared {
    mode: Mode,
    /// Create with `creationXml` arrived: the pool is seeded and the client
    /// waits for RUNSPACEPOOL_STATE Opened.
    opened: bool,
    /// Runspace pool id chosen by the client (the Create ShellId); every
    /// server PSRP message must echo it (the client strictly filters by it).
    rpid: Option<uuid::Uuid>,
    /// Server-assigned WSMan command id of the current pipeline.
    command_id: Option<uuid::Uuid>,
    /// PSRP pipeline id of the most recent CREATE_PIPELINE.
    pipeline_pid: Option<uuid::Uuid>,
    /// CREATE_PIPELINE payload bytes accumulated across the CommandLine
    /// first fragment and any Send fragments (large commands span several).
    /// The status marker is re-extracted from it on every Receive: the
    /// client generates a fresh marker per command.
    pipeline_payload: Vec<u8>,
    /// Whether a Signal arrived (Cancel mode advances to Stopped).
    signalled: bool,
    /// Wire violations observed by the mock (selector placement, shell or
    /// command id mismatch). Every test asserts this stays empty.
    violations: Vec<String>,
}

struct MockServer {
    addr: std::net::SocketAddr,
    ca_file: tempfile::NamedTempFile,
    counters: Arc<Counters>,
    shared: Arc<Mutex<Shared>>,
}

impl MockServer {
    async fn start(mode: Mode) -> Self {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("self-signed cert");
        let ca_file = tempfile::NamedTempFile::new().expect("temp CA file");
        ca_file.as_file().write_all(certified.cert.pem().as_bytes()).unwrap();

        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.clone().install_default();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![certified.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(
                        certified.key_pair.serialize_der(),
                    ),
                ),
            )
            .expect("server config");
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();
        let counters = Arc::new(Counters::default());
        let shared = Arc::new(Mutex::new(Shared {
            mode,
            opened: false,
            rpid: None,
            command_id: None,
            pipeline_pid: None,
            pipeline_payload: Vec::new(),
            signalled: false,
            violations: Vec::new(),
        }));
        {
            let counters = Arc::clone(&counters);
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let acceptor = acceptor.clone();
                    let counters = Arc::clone(&counters);
                    let shared = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let _ = handle_connection(stream, acceptor, counters, shared).await;
                    });
                }
            });
        }
        MockServer {
            addr,
            ca_file,
            counters,
            shared,
        }
    }

    fn target(&self, auth: WinrmAuth, tls: bool, timeout_secs: u64) -> WinrmTarget {
        WinrmTarget {
            name: format!("mock-{}", uuid::Uuid::new_v4()),
            host: "localhost".to_string(),
            port: self.addr.port(),
            transport: if tls { WinrmTransport::Https } else { WinrmTransport::Http },
            auth,
            username: "user".to_string(),
            password_source: WinrmPasswordSource::Env,
            ca_file: Some(self.ca_file.path().to_path_buf()),
            tags: Vec::new(),
            timeout_secs,
        }
    }

    fn executor(&self, auth: WinrmAuth, tls: bool, timeout_secs: u64) -> WinrmExecutor {
        std::env::set_var("WINRM_PASSWORD", "test-password");
        WinrmExecutor::new(
            self.target(auth, tls, timeout_secs),
            Arc::new(EnvSecretProvider::new()),
        )
        .expect("executor")
    }
}

// ---------------------------------------------------------------------------
// Mock protocol helpers
// ---------------------------------------------------------------------------

/// Extract an XML element attribute value (`<tag attr="value">`).
fn attribute_after(xml: &str, element: &str, attribute: &str) -> Option<String> {
    let tag_open = format!("<{element}");
    let start = xml.find(&tag_open)?;
    let rest = &xml[start..];
    let attr = format!("{attribute}=\"");
    let attr_start = rest.find(&attr)? + attr.len();
    let tail = &rest[attr_start..];
    let end = tail.find('"')?;
    Some(tail[..end].to_string())
}

/// Extract the text of the first `<tag ...>TEXT</tag>`.
fn element_text(xml: &str, element: &str) -> Option<String> {
    let open = format!("<{element}");
    let start = xml.find(&open)?;
    let rest = &xml[start..];
    let close = rest.find('>')?;
    let text = &rest[close + 1..];
    let end = text.find(&format!("</{element}>"))?;
    Some(text[..end].to_string())
}

/// Decode base64 the way the mock's helper functions receive it.
fn b64_decode(encoded: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()
}

/// Walk every packed PSRP fragment in a decoded byte blob, appending each
/// fragment's data to `out`. Returns false on a malformed fragment.
fn append_fragments(data: &[u8], out: &mut Vec<u8>) -> bool {
    let mut rest = data;
    while !rest.is_empty() {
        if rest.len() < 21 {
            return false;
        }
        let length = u32::from_be_bytes(rest[17..21].try_into().expect("4 bytes")) as usize;
        let end = 21 + length;
        if end > rest.len() {
            return false;
        }
        out.extend_from_slice(&rest[21..end]);
        rest = &rest[end..];
    }
    true
}

/// Parse the CommandLine Arguments payload: base64 of packed fragments whose
/// data holds the CREATE_PIPELINE PSRP message (40-byte header + payload).
/// Returns (message type, rpid, pid, first payload chunk).
fn parse_command_line_payload(xml: &str) -> Option<(u32, uuid::Uuid, uuid::Uuid, Vec<u8>)> {
    let arguments = element_text(xml, "rsp:Arguments")?;
    let bytes = b64_decode(&arguments)?;
    let mut message = Vec::new();
    if !append_fragments(&bytes, &mut message) || message.len() < 40 {
        return None;
    }
    let message_type = u32::from_le_bytes(message[4..8].try_into().ok()?);
    let rpid = uuid::Uuid::from_bytes_le(message[8..24].try_into().ok()?);
    let pid = uuid::Uuid::from_bytes_le(message[24..40].try_into().ok()?);
    Some((message_type, rpid, pid, message[40..].to_vec()))
}

/// Build the base64 the mock puts into one `<rsp:Stream>`: the complete PSRP
/// message (40-byte header with destination CLIENT + payload) travels as the
/// data of a single start+end fragment.
fn psrp_message_for(rpid: uuid::Uuid, message_type: u32, pid: uuid::Uuid, xml: &str) -> String {
    use base64::Engine;
    let payload = xml.as_bytes();
    let mut message = Vec::new();
    message.extend_from_slice(&1u32.to_le_bytes()); // destination CLIENT
    message.extend_from_slice(&message_type.to_le_bytes());
    message.extend_from_slice(&rpid.to_bytes_le());
    message.extend_from_slice(&pid.to_bytes_le());
    message.extend_from_slice(payload);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&1u64.to_be_bytes()); // object id
    bytes.extend_from_slice(&0u64.to_be_bytes()); // fragment id
    bytes.push(0x03); // start | end
    bytes.extend_from_slice(&(message.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&message);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn soap(xml: &str) -> String {
    format!(
        "<s:Envelope xmlns:s=\"{}\" xmlns:rsp=\"{}\"><s:Body>{}</s:Body></s:Envelope>",
        protocol::NS_SOAP,
        protocol::NS_RSP,
        xml
    )
}

async fn write_response(stream: &mut tokio_rustls::server::TlsStream<TcpStream>, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/soap+xml;charset=UTF-8\r\n\
         Content-Length: {}\r\n\
         Connection: keep-alive\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

async fn write_unauthorized(stream: &mut tokio_rustls::server::TlsStream<TcpStream>) {
    // A well-formed-looking NTLM type-1 challenge; the client must treat a
    // repeated 401 as credential rejection, not as a command error.
    let response = "HTTP/1.1 401 Unauthorized\r\n\
        WWW-Authenticate: Negotiate TlRMTVNTUAABAAAAAl4AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==\r\n\
        Content-Length: 0\r\n\
        Connection: keep-alive\r\n\r\n";
    stream.write_all(response.as_bytes()).await.unwrap();
}

/// Read one HTTP request (headers + body) from the stream.
async fn read_request(stream: &mut tokio_rustls::server::TlsStream<TcpStream>) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end;
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None; // client closed the connection
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            header_end = position + 4;
            break;
        }
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    }
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some(String::from_utf8_lossy(&buffer[..header_end + content_length]).to_string())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn handle_connection(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    counters: Arc<Counters>,
    shared: Arc<Mutex<Shared>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = acceptor.accept(stream).await?;
    loop {
        let Some(request) = read_request(&mut stream).await else {
            return Ok(());
        };
        let mode = shared.lock().unwrap_or_else(|p| p.into_inner()).mode;
        if mode == Mode::AuthFailure {
            // Count the operation so tests can assert the client reached the
            // endpoint, then reject the credentials on every leg.
            if request.contains(protocol::ACTION_CREATE) {
                counters.create.fetch_add(1, Ordering::SeqCst);
            } else if request.contains("shell/Command") {
                counters.command.fetch_add(1, Ordering::SeqCst);
            }
            write_unauthorized(&mut stream).await;
            continue;
        }
        if request.contains(protocol::ACTION_CREATE) {
            counters.create.fetch_add(1, Ordering::SeqCst);
            handle_create(&request, &shared);
            let shell_id = shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .rpid
                .map(|id| id.to_string())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            write_response(&mut stream, 200, &soap(&format!("<rsp:Shell ShellId=\"{shell_id}\"/>"))).await;
        } else if request.contains("shell/Command") {
            counters.command.fetch_add(1, Ordering::SeqCst);
            let check = { let shared = shared.lock().unwrap_or_else(|p| p.into_inner());
                validate_operation(&request, &shared, "Command") };
            if let Err(violation) = check {
                record_violation(&shared, violation);
                write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>selector mismatch</s:Text></s:Reason></s:Fault>")).await;
                continue;
            }
            let command_id = handle_command(&request, &shared);
            write_response(
                &mut stream,
                200,
                &soap(&format!("<rsp:CommandResponse><rsp:CommandId>{command_id}</rsp:CommandId></rsp:CommandResponse>")),
            )
            .await;
        } else if request.contains("shell/Send") {
            counters.send.fetch_add(1, Ordering::SeqCst);
            let check = { let shared = shared.lock().unwrap_or_else(|p| p.into_inner());
                validate_operation(&request, &shared, "Send") };
            if let Err(violation) = check {
                record_violation(&shared, violation);
                write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>selector mismatch</s:Text></s:Reason></s:Fault>")).await;
                continue;
            }
            handle_send(&request, &shared);
            write_response(&mut stream, 200, &soap("<rsp:SendResponse/>")).await;
        } else if request.contains("shell/Receive") {
            counters.receive.fetch_add(1, Ordering::SeqCst);
            let check = { let shared = shared.lock().unwrap_or_else(|p| p.into_inner());
                validate_operation(&request, &shared, "Receive") };
            if let Err(violation) = check {
                record_violation(&shared, violation);
                write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>selector mismatch</s:Text></s:Reason></s:Fault>")).await;
                continue;
            }
            let body = handle_receive(&shared);
            write_response(&mut stream, 200, &soap(&body)).await;
        } else if request.contains("shell/Signal") {
            counters.signal.fetch_add(1, Ordering::SeqCst);
            let check = { let shared = shared.lock().unwrap_or_else(|p| p.into_inner());
                validate_operation(&request, &shared, "Signal") };
            if let Err(violation) = check {
                record_violation(&shared, violation);
                write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>selector mismatch</s:Text></s:Reason></s:Fault>")).await;
                continue;
            }
            shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .signalled = true;
            write_response(&mut stream, 200, &soap("<rsp:SignalResponse/>")).await;
        } else if request.contains(protocol::ACTION_DELETE) {
            counters.delete.fetch_add(1, Ordering::SeqCst);
            let check = { let shared = shared.lock().unwrap_or_else(|p| p.into_inner());
                validate_operation(&request, &shared, "Delete") };
            if let Err(violation) = check {
                record_violation(&shared, violation);
                write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>selector mismatch</s:Text></s:Reason></s:Fault>")).await;
                continue;
            }
            write_response(&mut stream, 200, &soap("<rsp:DeleteResponse/>")).await;
        } else {
            write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>unknown action</s:Text></s:Reason></s:Fault>")).await;
        }
    }
}

/// Validate an operation envelope the way a real WinRM service would:
/// the SelectorSet must sit inside `s:Header` and address the shell this
/// mock created (plus the current pipeline for Send/Signal/receive-with-
/// id — the ids travel as `CommandId` attributes on the body elements).
fn validate_operation(request: &str, shared: &Shared, operation: &str) -> Result<(), String> {
    let header_end = request
        .find("</s:Header>")
        .ok_or_else(|| format!("{operation}: missing </s:Header>"))?;
    let selector = request
        .find("SelectorSet")
        .ok_or_else(|| format!("{operation}: missing SelectorSet"))?;
    if selector > header_end {
        return Err(format!("{operation}: SelectorSet outside s:Header"));
    }
    if let Some(expected) = shared.rpid {
        let value = selector_value(request, "ShellId")
            .ok_or_else(|| format!("{operation}: missing ShellId selector"))?;
        if uuid::Uuid::parse_str(&value).ok() != Some(expected) {
            return Err(format!("{operation}: ShellId {value} != {expected}"));
        }
    }
    // `Command`'s `CommandId` attribute is the client-chosen PSRP pipeline
    // id, not the server command id, so only the other operations compare
    // against the stored WSMan command id.
    if let Some(after) = request.find("CommandId=\"") {
        let value = &request[after + "CommandId=\"".len()..];
        let value = value.split('"').next().unwrap_or_default();
        if operation != "Command" {
            match shared.command_id {
                Some(expected) if uuid::Uuid::parse_str(value).ok() != Some(expected) => {
                    return Err(format!("{operation}: CommandId {value} != {expected}"));
                }
                _ => {}
            }
        }
    } else if matches!(operation, "Send" | "Signal" | "Command") {
        return Err(format!("{operation}: missing CommandId attribute"));
    }
    Ok(())
}

fn selector_value(request: &str, name: &str) -> Option<String> {
    let needle = format!("Name=\"{name}\">");
    let start = request.find(&needle)? + needle.len();
    let end = request[start..].find("</wsman:Selector>")? + start;
    Some(request[start..end].trim().to_string())
}

fn record_violation(shared: &Arc<Mutex<Shared>>, violation: String) {
    shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .violations
        .push(violation);
}

/// Create: the ShellId attribute IS the client-chosen runspace pool id, and
/// the body must carry the PSRP creationXml seed.
fn handle_create(request: &str, shared: &Arc<Mutex<Shared>>) {
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(shell_id) = attribute_after(request, "rsp:Shell", "ShellId") {
        guard.rpid = uuid::Uuid::parse_str(&shell_id).ok();
    }
    if request.contains("<creationXml ") {
        guard.opened = true;
    }
}

/// Command: the CREATE_PIPELINE message starts in Arguments; remember the
/// pipeline and the first payload chunk. Returns the server command id.
fn handle_command(request: &str, shared: &Arc<Mutex<Shared>>) -> uuid::Uuid {
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    let command_id = uuid::Uuid::new_v4();
    guard.command_id = Some(command_id);
    if let Some((message_type, _rpid, pid, payload)) = parse_command_line_payload(request) {
        if message_type == protocol::MT_CREATE_PIPELINE {
            guard.pipeline_pid = Some(pid);
            guard.pipeline_payload = payload;
        }
    }
    command_id
}

/// Send: remaining CREATE_PIPELINE fragments; append their data so Receive
/// can extract the status marker even for multi-fragment commands.
fn handle_send(request: &str, shared: &Arc<Mutex<Shared>>) {
    let Some(stream) = element_text(request, "rsp:Stream") else {
        return;
    };
    let Some(bytes) = b64_decode(&stream) else {
        return;
    };
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    let mut data = Vec::new();
    if append_fragments(&bytes, &mut data) {
        // Skip the 40-byte message header if this Send carries a whole new
        // message (it does not during pipeline dispatch; fragments only).
        guard.pipeline_payload.extend_from_slice(&data);
    }
}

/// Extract the `__FILAR_<uuid>__` status marker from the accumulated
/// pipeline payload (the invocation script embeds it).
fn marker_from_payload(payload: &[u8]) -> Option<String> {
    let script = String::from_utf8_lossy(payload);
    let start = script.find("__FILAR_")?;
    let tail = &script[start..];
    // Skip the "__FILAR_" prefix itself when looking for the closing "__"
    // after the uuid.
    let end = tail[8..].find("__")?;
    Some(tail[..8 + end + 2].to_string())
}

fn handle_receive(shared: &Arc<Mutex<Shared>>) -> String {
    let guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    let rpid = guard.rpid.unwrap_or_else(uuid::Uuid::nil);
    let command_id = guard.command_id.unwrap_or_else(uuid::Uuid::nil);
    if !guard.opened {
        // The Create carrying `creationXml` has not arrived yet.
        return "<rsp:ReceiveResponse/>".to_string();
    }
    if guard.pipeline_pid.is_none() {
        // Pool negotiation: a real server queues SESSION_CAPABILITY and
        // RUNSPACEPOOL_STATE Opened after the Create that seeded the pool
        // (pypsrp RunspacePool.open polls Receive for exactly these).
        return format!(
            "<rsp:ReceiveResponse>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
             </rsp:ReceiveResponse>",
            psrp_message_for(
                rpid,
                protocol::MT_SESSION_CAPABILITY,
                uuid::Uuid::nil(),
                "<Obj RefId=\"0\"><MS><S N=\"protocolversion\">2.3</S>\
                   <S N=\"PSVersion\">2.0</S><S N=\"SerializationVersion\">1.1.0.1</S>\
                 </MS></Obj>"
            ),
            psrp_message_for(
                rpid,
                protocol::MT_RUNSPACEPOOL_STATE,
                uuid::Uuid::nil(),
                "<Obj RefId=\"0\"><MS><I32 N=\"RunspaceState\">2</I32></MS></Obj>"
            )
        );
    }
    let marker = marker_from_payload(&guard.pipeline_payload);
    match guard.mode {
        Mode::Timeout => "<rsp:ReceiveResponse/>".to_string(),
        Mode::Cancel => {
            if guard.signalled {
                format!(
                    "<rsp:ReceiveResponse>\
                       <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
                     </rsp:ReceiveResponse>",
                    psrp_message_for(
                        rpid,
                        protocol::MT_PIPELINE_STATE,
                        uuid::Uuid::nil(),
                        "<Obj RefId=\"0\"><MS><I32 N=\"PipelineState\">3</I32></MS></Obj>"
                    )
                )
            } else {
                format!(
                    "<rsp:ReceiveResponse>\
                       <rsp:CommandState State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Running\"\
                         CommandId=\"{command_id}\"/>\
                     </rsp:ReceiveResponse>"
                )
                    .to_string()
            }
        }
        Mode::Success | Mode::AuthFailure => {
            let pid = guard.pipeline_pid.unwrap_or_else(uuid::Uuid::nil);
            let status_line = marker
                .map(|marker| {
                    use base64::Engine;
                    let record = base64::engine::general_purpose::STANDARD
                        .encode("True|3|C:\\dir");
                    format!("{marker}{record}__END__")
                })
                .unwrap_or_default();
            format!(
                "<rsp:ReceiveResponse>\
                   <rsp:Stream Name=\"stdout\" CommandId=\"{command_id}\">{}</rsp:Stream>\
                   <rsp:Stream Name=\"stderr\" CommandId=\"{command_id}\">{}</rsp:Stream>\
                   <rsp:Stream Name=\"stdout\" CommandId=\"{command_id}\">{}</rsp:Stream>\
                   <rsp:CommandState State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done\" CommandId=\"{command_id}\">\
                     <rsp:ExitCode>3</rsp:ExitCode>\
                   </rsp:CommandState>\
                 </rsp:ReceiveResponse>",
                psrp_message_for(
                    rpid,
                    protocol::MT_PIPELINE_OUTPUT,
                    pid,
                    "<S>hello</S><S>world</S>"
                ),
                psrp_message_for(
                    rpid,
                    protocol::MT_ERROR_RECORD,
                    pid,
                    "<Obj RefId=\"0\"><MS><Obj N=\"Exception\" RefId=\"1\"><MS>\
                       <S N=\"Message\">boom</S></MS></Obj></MS></Obj>"
                ),
                psrp_message_for(rpid, protocol::MT_PIPELINE_OUTPUT, pid, &format!("<S>{status_line}</S>")),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Cancellation Signals are fire-and-forget by design (the Signal response
/// must not enter the ordered sealed-response sequence), so tests poll the
/// counter instead of asserting synchronously.
async fn wait_for_count(counter: &AtomicUsize, expected: usize) {
    for _ in 0..100 {
        if counter.load(Ordering::SeqCst) >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("counter did not reach {expected}");
}

#[tokio::test]
async fn mock_success_captures_stdout_stderr_exit_cwd_and_close() {
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);

    let result = executor.run("Get-Item .").await.expect("command succeeds");
    assert_eq!(result.exit_code, Some(3));
    assert!(result.stdout.contains("hello"), "stdout: {}", result.stdout);
    assert!(result.stdout.contains("world"), "stdout: {}", result.stdout);
    assert!(!result.stdout.contains("__FILAR_"), "status record leaked: {}", result.stdout);
    assert!(result.stderr.contains("boom"), "stderr: {}", result.stderr);
    assert_eq!(result.cwd.as_deref(), Some("C:\\dir"));

    // Streaming path delivers the same data as events.
    let mut events = executor.run_streaming("Get-Item .").await.expect("streaming");
    let mut streamed_stdout = String::new();
    let mut streamed_stderr = String::new();
    let mut exit = None;
    while let Some(event) = events.recv().await {
        match event {
            StreamEvent::Stdout(text) => streamed_stdout.push_str(&text),
            StreamEvent::Stderr(text) => streamed_stderr.push_str(&text),
            StreamEvent::Exit(code) => exit = code,
        }
    }
    assert!(streamed_stdout.contains("hello"), "{streamed_stdout}");
    assert!(!streamed_stdout.contains("__FILAR_"), "{streamed_stdout}");
    assert!(streamed_stderr.contains("boom"), "{streamed_stderr}");
    assert_eq!(exit, Some(3));

    // The shell/runspace is persistent: both commands ran on the single
    // session, and close() deleted exactly that shell.
    executor.close().await.expect("close");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 1, "one persistent session");
    assert_eq!(server.counters.delete.load(Ordering::SeqCst), 1);
    assert!(server.counters.signal.load(Ordering::SeqCst) == 0);
    let violations = &server.shared.lock().unwrap_or_else(|p| p.into_inner()).violations;
    assert!(violations.is_empty(), "wire violations: {violations:?}");
}

#[tokio::test]
async fn mock_large_command_sends_remaining_fragments_over_send() {
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);

    // A command larger than one fragment forces the remaining CREATE_PIPELINE
    // fragments through WSMan Send while the status record stays parseable.
    let big = format!("Write-Output '{}'", "x".repeat(48 * 1024));
    let result = executor.run(&big).await.expect("large command succeeds");
    assert_eq!(result.exit_code, Some(3));
    assert!(
        server.counters.send.load(Ordering::SeqCst) >= 1,
        "remaining fragments must travel over Send"
    );
    assert!(!result.stdout.contains("__FILAR_"), "status record leaked: {}", result.stdout);
    assert_eq!(result.cwd.as_deref(), Some("C:\\dir"));
    let violations = &server.shared.lock().unwrap_or_else(|p| p.into_inner()).violations;
    assert!(violations.is_empty(), "wire violations: {violations:?}");
}

#[tokio::test]
async fn mock_authentication_failure_is_not_retried_as_a_command() {
    let server = MockServer::start(Mode::AuthFailure).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);

    let error = executor.run("whoami").await.expect_err("auth failure surfaces");
    let message = error.to_string();
    assert!(
        message.contains("401") || message.contains("credentials"),
        "{message}"
    );
    // The credentials were rejected before any WSMan operation succeeded;
    // the client must not hammer the endpoint.
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 1);
    assert_eq!(server.counters.command.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mock_timeout_sends_signal_without_execution_lock() {
    let server = MockServer::start(Mode::Timeout).await;
    let executor = server.executor(WinrmAuth::Basic, true, 2);

    let error = executor.run("Start-Sleep 60").await.expect_err("timeout");
    assert!(error.to_string().contains("timed out"), "{error}");
    // The timeout must have fired the same Signal path as cancel.
    wait_for_count(&server.counters.signal, 1).await;
    assert_eq!(server.counters.signal.load(Ordering::SeqCst), 1);
    let violations = &server.shared.lock().unwrap_or_else(|p| p.into_inner()).violations;
    assert!(violations.is_empty(), "wire violations: {violations:?}");
}

#[tokio::test]
async fn mock_cancel_uses_independent_signal_and_returns_no_exit() {
    let server = MockServer::start(Mode::Cancel).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);

    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 60").await })
    };
    // Let the pipeline start polling, then cancel from outside.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    executor.cancel().await.expect("cancel accepted");

    let error = running.await.unwrap().expect_err("cancelled command errors");
    assert!(error.to_string().contains("cancelled"), "{error}");
    wait_for_count(&server.counters.signal, 1).await;
    assert_eq!(server.counters.signal.load(Ordering::SeqCst), 1);
    let violations = &server.shared.lock().unwrap_or_else(|p| p.into_inner()).violations;
    assert!(violations.is_empty(), "wire violations: {violations:?}");
}

#[tokio::test]
async fn invalid_server_certificate_is_rejected() {
    let server = MockServer::start(Mode::Success).await;
    // No ca_file: the self-signed certificate must fail verification.
    let mut target = server.target(WinrmAuth::Basic, true, 30);
    target.ca_file = None;
    std::env::set_var("WINRM_PASSWORD", "test-password");
    let executor = WinrmExecutor::new(target, Arc::new(EnvSecretProvider::new())).expect("executor");

    let error = executor.run("whoami").await.expect_err("bad certificate rejected");
    let message = error.to_string().to_lowercase();
    assert!(
        message.contains("certificate") || message.contains("tls") || message.contains("connect"),
        "{message}"
    );
}

/// Real Windows roundtrip. Run manually:
///
/// ```sh
/// FILAR_WINRM_TEST_HOST=192.0.2.10 \
/// WINRM_PASSWORD='...' \
/// cargo test -p filar-transport --features winrm -- --ignored real_windows
/// ```
///
/// Optional: FILAR_WINRM_TEST_PORT (default 5985),
/// FILAR_WINRM_TEST_CA_FILE for a private CA. Note: `cmd /c exit 7` is used
/// instead of a bare `exit 7`, which would tear the pipeline down before
/// the status record is written.
#[tokio::test]
#[ignore]
async fn real_windows_winrm_roundtrip() {
    use filar_core::WinrmPasswordSource;

    let Ok(host) = std::env::var("FILAR_WINRM_TEST_HOST") else {
        eprintln!("FILAR_WINRM_TEST_HOST is not set; skipping");
        return;
    };
    let username = std::env::var("FILAR_WINRM_TEST_USERNAME")
        .unwrap_or_else(|_| std::env::var("USERNAME").expect("FILAR_WINRM_TEST_USERNAME"));
    let port = std::env::var("FILAR_WINRM_TEST_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5985);
    let target = WinrmTarget {
        name: "real-windows-test".to_string(),
        host,
        port,
        transport: WinrmTransport::Http,
        auth: WinrmAuth::Ntlm,
        username,
        password_source: WinrmPasswordSource::Env,
        ca_file: std::env::var_os("FILAR_WINRM_TEST_CA_FILE").map(Into::into),
        tags: Vec::new(),
        timeout_secs: 60,
    };
    let executor = WinrmExecutor::new(target, Arc::new(EnvSecretProvider::new())).expect("real target");
    let result = executor
        .run("$PSVersionTable.PSVersion.ToString(); Write-Error 'stderr-check'; cmd /c exit 7")
        .await
        .expect("real command");
    assert_eq!(result.exit_code, Some(7));
    assert!(result.stderr.contains("stderr-check"), "stderr: {}", result.stderr);
    executor.close().await.expect("close");
}
