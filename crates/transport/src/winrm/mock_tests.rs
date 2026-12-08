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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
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
#[derive(Debug, Default)]
struct Shared {
    mode: Mode,
    /// Shells created and not yet deleted; operations must address one.
    shells: Vec<uuid::Uuid>,
    /// Whether the last CREATE_PIPELINE fragment received carried END: a
    /// real defragmenter would not start an incomplete pipeline.
    pipeline_complete: bool,
    /// Fault injection, settable per test through [`MockServer::configure`].
    faults: Faults,
    /// Rendezvous for `Faults::hold_command`: notified when a held Command
    /// arrives; the handler then waits on `release` before answering.
    command_entered: Arc<tokio::sync::Notify>,
    command_release: Arc<tokio::sync::Notify>,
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
    /// WSMan `SessionId` of every request, by operation, in arrival order:
    /// each client has its own, so a cleanup on a fresh connection shows a
    /// SessionId the Create did not use (#777).
    session_ids: Vec<(&'static str, String)>,
    /// Every (shell, WSMan command id) the server issued. A Signal may come
    /// late, over a cleanup connection, for a command of a shell that is
    /// still live while the next session already runs (#777).
    issued_commands: Vec<(uuid::Uuid, uuid::Uuid)>,
}

/// Per-operation fault injection.
#[derive(Debug, Default, Clone)]
struct Faults {
    /// Delay before answering Command (the dispatch window).
    command_delay_ms: u64,
    /// Answer Command with a SOAP fault.
    command_fault: bool,
    /// Answer Command with 200 but no usable CommandId.
    omit_command_id: bool,
    /// Answer Send with a SOAP fault.
    send_fault: bool,
    /// Answer Signal with a SOAP fault.
    signal_fault: bool,
    /// Answer Delete with a SOAP fault.
    delete_fault: bool,
    /// Pool Receive reports the pool Closed instead of Opened.
    pool_refuses: bool,
    /// Command Receives answered with the operation-timeout fault (HTTP 500)
    /// before real output.
    quiet_receives: usize,
    /// Command Receive answered with HTTP 401.
    receive_unauthorized: bool,
    /// Hold Command until the test releases it (deterministic dispatch
    /// window instead of a timed delay).
    hold_command: bool,
    /// Hold the first pool Receive (pool negotiation) the same way.
    hold_pool_receive: bool,
    /// Advertise PSRP 2.2 in SESSION_CAPABILITY (sent with a nil RPID).
    protocol_2_2: bool,
    /// Extra stdout values in the first output message (stream flooding).
    extra_outputs: usize,
    /// Replace the default `hello`/`world` output with these pipeline
    /// objects, one PIPELINE_OUTPUT message each, as a real server sends
    /// them (#782). CLIXML escapes such as `_x000A_` are allowed.
    output_objects: Vec<&'static str>,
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
            ..Shared::default()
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

    /// Change fault injection between commands.
    fn configure(&self, change: impl FnOnce(&mut Faults)) {
        change(&mut self.shared.lock().unwrap_or_else(|p| p.into_inner()).faults);
    }

    /// Switch the Receive behaviour between commands.
    fn set_mode(&self, mode: Mode) {
        self.shared.lock().unwrap_or_else(|p| p.into_inner()).mode = mode;
    }

    /// Wait until a held Command reached the mock.
    async fn command_entered(&self) {
        let entered = self.shared.lock().unwrap_or_else(|p| p.into_inner()).command_entered.clone();
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("Command reached the mock");
    }

    /// Let a held Command answer.
    fn release_command(&self) {
        self.shared.lock().unwrap_or_else(|p| p.into_inner()).command_release.notify_one();
    }

    fn last_pipeline_payload(&self) -> String {
        String::from_utf8_lossy(&self.shared.lock().unwrap_or_else(|p| p.into_inner()).pipeline_payload)
            .into_owned()
    }

    fn assert_no_violations(&self) {
        let violations = &self.shared.lock().unwrap_or_else(|p| p.into_inner()).violations;
        assert!(violations.is_empty(), "wire violations: {violations:?}");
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
/// fragment's data to `out`. Returns the flags of the last fragment, or
/// `None` on a malformed blob.
fn append_fragments(data: &[u8], out: &mut Vec<u8>) -> Option<u8> {
    let mut rest = data;
    let mut flags = None;
    while !rest.is_empty() {
        if rest.len() < 21 {
            return None;
        }
        let length = u32::from_be_bytes(rest[17..21].try_into().expect("4 bytes")) as usize;
        let end = 21 + length;
        if end > rest.len() {
            return None;
        }
        flags = Some(rest[16]);
        out.extend_from_slice(&rest[21..end]);
        rest = &rest[end..];
    }
    flags
}

/// Parse the CommandLine Arguments payload: base64 of packed fragments whose
/// data holds the CREATE_PIPELINE PSRP message (40-byte header + payload).
/// Returns (message type, rpid, pid, first payload chunk, END seen).
fn parse_command_line_payload(xml: &str) -> Option<(u32, uuid::Uuid, uuid::Uuid, Vec<u8>, bool)> {
    let arguments = element_text(xml, "rsp:Arguments")?;
    let bytes = b64_decode(&arguments)?;
    let mut message = Vec::new();
    let flags = append_fragments(&bytes, &mut message)?;
    if message.len() < 40 {
        return None;
    }
    let message_type = u32::from_le_bytes(message[4..8].try_into().ok()?);
    let rpid = uuid::Uuid::from_bytes_le(message[8..24].try_into().ok()?);
    let pid = uuid::Uuid::from_bytes_le(message[24..40].try_into().ok()?);
    let complete = flags & protocol::FRAGMENT_FLAG_END != 0;
    Some((message_type, rpid, pid, message[40..].to_vec(), complete))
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
        500 => "Internal Server Error",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/soap+xml;charset=UTF-8\r\n\
         Content-Length: {}\r\n\
         Connection: keep-alive\r\n\r\n{body}",
        body.len()
    );
    // The client may have gone away (aborted run): not a mock failure.
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn write_unauthorized(stream: &mut tokio_rustls::server::TlsStream<TcpStream>) {
    // A well-formed-looking NTLM type-1 challenge; the client must treat a
    // repeated 401 as credential rejection, not as a command error.
    let response = "HTTP/1.1 401 Unauthorized\r\n\
        WWW-Authenticate: Negotiate TlRMTVNTUAABAAAAAl4AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==\r\n\
        Content-Length: 0\r\n\
        Connection: keep-alive\r\n\r\n";
    let _ = stream.write_all(response.as_bytes()).await;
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

/// A SOAP fault body; `code` adds a `WSManFault` detail.
fn fault_body(reason: &str, code: Option<u32>) -> String {
    let detail = code
        .map(|code| {
            format!(
                "<s:Detail><f:WSManFault xmlns:f=\"http://schemas.microsoft.com/wbem/wsman/1/wsmanfault\" \
                 Code=\"{code}\" Machine=\"mock\"><f:Message>{reason}</f:Message></f:WSManFault></s:Detail>"
            )
        })
        .unwrap_or_default();
    soap(&format!(
        "<s:Fault><s:Code><s:Value>s:Receiver</s:Value></s:Code>\
         <s:Reason><s:Text xml:lang=\"en-US\">{reason}</s:Text></s:Reason>{detail}</s:Fault>"
    ))
}

/// The `OperationTimeout` of a Receive (`PT1.500S`). A malformed or
/// negative value is an error, never a panic.
fn operation_timeout(request: &str) -> Result<std::time::Duration, String> {
    let text = element_text(request, "wsman:OperationTimeout")
        .ok_or_else(|| "Receive: missing OperationTimeout".to_string())?;
    let seconds: f64 = text
        .strip_prefix("PT")
        .and_then(|rest| rest.strip_suffix('S'))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("Receive: malformed OperationTimeout {text}"))?;
    std::time::Duration::try_from_secs_f64(seconds)
        .map_err(|error| format!("Receive: invalid OperationTimeout {text}: {error}"))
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
        let (mode, faults) = {
            let guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            (guard.mode, guard.faults.clone())
        };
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
        let operation = if request.contains(protocol::ACTION_CREATE) {
            "Create"
        } else if request.contains("shell/Command") {
            "Command"
        } else if request.contains("shell/Send") {
            "Send"
        } else if request.contains("shell/Receive") {
            "Receive"
        } else if request.contains("shell/Signal") {
            "Signal"
        } else if request.contains(protocol::ACTION_DELETE) {
            "Delete"
        } else {
            write_response(&mut stream, 500, &fault_body("unknown action", None)).await;
            continue;
        };
        let counter = match operation {
            "Create" => &counters.create,
            "Command" => &counters.command,
            "Send" => &counters.send,
            "Receive" => &counters.receive,
            "Signal" => &counters.signal,
            _ => &counters.delete,
        };
        counter.fetch_add(1, Ordering::SeqCst);
        if let Some(id) = request
            .split("<wsmv:SessionId")
            .nth(1)
            .and_then(|rest| rest.split('>').nth(1))
            .and_then(|rest| rest.split('<').next())
        {
            shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session_ids
                .push((operation, id.to_string()));
        }
        if operation == "Create" {
            handle_create(&request, &shared);
            let shell_id = shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .rpid
                .map(|id| id.to_string())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            write_response(&mut stream, 200, &soap(&format!("<rsp:Shell ShellId=\"{shell_id}\"/>"))).await;
            continue;
        }
        let check = {
            let guard = shared.lock().unwrap_or_else(|p| p.into_inner());
            validate_operation(&request, &guard, operation)
        };
        if let Err(violation) = check {
            record_violation(&shared, violation);
            write_response(&mut stream, 500, &fault_body("selector mismatch", None)).await;
            continue;
        }
        match operation {
            "Command" => {
                if faults.command_delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(faults.command_delay_ms)).await;
                }
                if faults.hold_command {
                    let (entered, release) = {
                        let guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                        (guard.command_entered.clone(), guard.command_release.clone())
                    };
                    entered.notify_one();
                    release.notified().await;
                }
                if faults.command_delay_ms > 0 || faults.hold_command {
                    // The shell may have been deleted (and another created)
                    // while this Command waited: a real server would refuse
                    // it rather than touch the new shell's pipeline.
                    let check = {
                        let guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                        validate_operation(&request, &guard, operation)
                    };
                    if check.is_err() {
                        write_response(&mut stream, 500, &fault_body("shell no longer exists", None)).await;
                        continue;
                    }
                }
                if faults.command_fault {
                    write_response(&mut stream, 500, &fault_body("command refused", None)).await;
                    continue;
                }
                let command_id = handle_command(&request, &shared);
                let body = if faults.omit_command_id {
                    "<rsp:CommandResponse><rsp:CommandId>not-a-uuid</rsp:CommandId></rsp:CommandResponse>"
                        .to_string()
                } else {
                    format!("<rsp:CommandResponse><rsp:CommandId>{command_id}</rsp:CommandId></rsp:CommandResponse>")
                };
                write_response(&mut stream, 200, &soap(&body)).await;
            }
            "Send" => {
                if faults.send_fault {
                    write_response(&mut stream, 500, &fault_body("send refused", None)).await;
                    continue;
                }
                handle_send(&request, &shared);
                write_response(&mut stream, 200, &soap("<rsp:SendResponse/>")).await;
            }
            "Receive" => {
                let for_command = request.contains("CommandId=\"");
                if !for_command && faults.hold_pool_receive {
                    let (entered, release) = {
                        let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                        guard.faults.hold_pool_receive = false;
                        (guard.command_entered.clone(), guard.command_release.clone())
                    };
                    entered.notify_one();
                    release.notified().await;
                }
                if for_command && faults.receive_unauthorized {
                    write_unauthorized(&mut stream).await;
                    continue;
                }
                let quiet = for_command && {
                    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.faults.quiet_receives > 0 {
                        guard.faults.quiet_receives -= 1;
                        true
                    } else {
                        false
                    }
                };
                if for_command && (quiet || mode == Mode::Timeout) {
                    // A real server holds a quiet Receive for its
                    // OperationTimeout, then answers with fault 2150858793.
                    let wait = match operation_timeout(&request) {
                        Ok(wait) => wait,
                        Err(violation) => {
                            record_violation(&shared, violation);
                            write_response(&mut stream, 500, &fault_body("invalid OperationTimeout", None)).await;
                            continue;
                        }
                    };
                    let wait = if quiet { wait.min(std::time::Duration::from_millis(50)) } else { wait };
                    tokio::time::sleep(wait).await;
                    write_response(
                        &mut stream,
                        500,
                        &fault_body(
                            "The WS-Management service cannot complete the operation within the time specified in OperationTimeout.",
                            Some(protocol::WINRM_RECEIVE_TIMEOUT_FAULT),
                        ),
                    )
                    .await;
                    continue;
                }
                let body = handle_receive(&shared, for_command);
                write_response(&mut stream, 200, &soap(&body)).await;
            }
            "Signal" => {
                shared.lock().unwrap_or_else(|p| p.into_inner()).signalled = true;
                if faults.signal_fault {
                    write_response(&mut stream, 500, &fault_body("signal refused", None)).await;
                    continue;
                }
                write_response(&mut stream, 200, &soap("<rsp:SignalResponse/>")).await;
            }
            _ => {
                if faults.delete_fault {
                    write_response(&mut stream, 500, &fault_body("delete refused", None)).await;
                    continue;
                }
                if let Some(shell) = header_selector(&request, "ShellId")
                    .and_then(|value| uuid::Uuid::parse_str(&value).ok())
                {
                    shared
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .shells
                        .retain(|known| *known != shell);
                }
                write_response(&mut stream, 200, &soap("<rsp:DeleteResponse/>")).await;
            }
        }
    }
}

/// Validate an operation envelope the way a real WinRM service would:
/// the ShellId selector must sit in the `SelectorSet` inside `s:Header` and
/// address a live shell this mock created; Send/Signal and command Receives
/// must carry the server-assigned command id (the ids travel as `CommandId`
/// attributes on the body elements).
fn validate_operation(request: &str, shared: &Shared, operation: &str) -> Result<(), String> {
    let value = header_selector(request, "ShellId")
        .ok_or_else(|| format!("{operation}: no ShellId selector in the header SelectorSet"))?;
    let shell = uuid::Uuid::parse_str(&value).map_err(|_| format!("{operation}: bad ShellId {value}"))?;
    if !shared.shells.contains(&shell) {
        return Err(format!("{operation}: ShellId {value} is not a live shell"));
    }
    // `Command`'s `CommandId` attribute is the client-chosen PSRP pipeline
    // id, not the server command id, so only the other operations compare
    // against the stored WSMan command id. A Receive without one is a pool
    // Receive and stays valid.
    match body_command_id(request) {
        // A Signal addresses a command this live shell was issued, possibly
        // an earlier one: cleanup after a stop runs on its own connection
        // and may arrive after the next session started (#777).
        Some(value) if operation == "Signal" => {
            let issued = uuid::Uuid::parse_str(&value)
                .is_ok_and(|id| shared.issued_commands.contains(&(shell, id)));
            if !issued {
                return Err(format!("Signal: CommandId {value} was not issued to shell {shell}"));
            }
        }
        Some(value) if operation != "Command" => {
            if uuid::Uuid::parse_str(&value).ok() != shared.command_id || shared.command_id.is_none() {
                return Err(format!("{operation}: CommandId {value} != {:?}", shared.command_id));
            }
        }
        Some(_) => {}
        None if matches!(operation, "Send" | "Signal" | "Command") => {
            return Err(format!("{operation}: missing CommandId attribute"));
        }
        None => {}
    }
    Ok(())
}

/// A selector value, looked up only inside the `SelectorSet` of `s:Header`.
fn header_selector(request: &str, name: &str) -> Option<String> {
    let header_end = request.find("</s:Header>")?;
    let header = &request[..header_end];
    let set_start = header.find("<wsman:SelectorSet>")?;
    let set_end = header[set_start..].find("</wsman:SelectorSet>")? + set_start;
    let set = &header[set_start..set_end];
    let needle = format!("Name=\"{name}\">");
    let start = set.find(&needle)? + needle.len();
    let end = set[start..].find("</wsman:Selector>")? + start;
    Some(set[start..end].trim().to_string())
}

/// The `CommandId` attribute of the SOAP body, if any.
fn body_command_id(request: &str) -> Option<String> {
    let body = &request[request.find("<s:Body")?..];
    let after = body.find("CommandId=\"")? + "CommandId=\"".len();
    Some(body[after..].split('"').next()?.to_string())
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
        if let Some(rpid) = guard.rpid {
            guard.shells.push(rpid);
        }
    }
    // A fresh shell starts without a pipeline.
    guard.pipeline_pid = None;
    guard.command_id = None;
    guard.signalled = false;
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
    if let Some(shell) = header_selector(request, "ShellId")
        .and_then(|value| uuid::Uuid::parse_str(&value).ok())
    {
        guard.issued_commands.push((shell, command_id));
    }
    guard.signalled = false;
    if let Some((message_type, _rpid, pid, payload, complete)) = parse_command_line_payload(request) {
        if message_type == protocol::MT_CREATE_PIPELINE {
            guard.pipeline_pid = Some(pid);
            guard.pipeline_payload = payload;
            guard.pipeline_complete = complete;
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
    if let Some(flags) = append_fragments(&bytes, &mut data) {
        // Continuation fragments only: their data extends the payload.
        guard.pipeline_payload.extend_from_slice(&data);
        guard.pipeline_complete = flags & protocol::FRAGMENT_FLAG_END != 0;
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

fn handle_receive(shared: &Arc<Mutex<Shared>>, for_command: bool) -> String {
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    let rpid = guard.rpid.unwrap_or_else(uuid::Uuid::nil);
    let command_id = guard.command_id.unwrap_or_else(uuid::Uuid::nil);
    if !guard.opened {
        // The Create carrying `creationXml` has not arrived yet.
        return "<rsp:ReceiveResponse/>".to_string();
    }
    if !for_command {
        // A pool Receive never carries pipeline output.
        if guard.pipeline_pid.is_some() {
            return "<rsp:ReceiveResponse/>".to_string();
        }
        if guard.faults.pool_refuses {
            return format!(
                "<rsp:ReceiveResponse><rsp:Stream Name=\"stdout\">{}</rsp:Stream></rsp:ReceiveResponse>",
                psrp_message_for(
                    rpid,
                    protocol::MT_RUNSPACEPOOL_STATE,
                    uuid::Uuid::nil(),
                    "<Obj RefId=\"0\"><MS><I32 N=\"RunspaceState\">4</I32></MS></Obj>"
                )
            );
        }
        // Pool negotiation: a real server queues SESSION_CAPABILITY and
        // RUNSPACEPOOL_STATE Opened after the Create that seeded the pool
        // (pypsrp RunspacePool.open polls Receive for exactly these).
        return format!(
            "<rsp:ReceiveResponse>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
             </rsp:ReceiveResponse>",
            // [MS-PSRP]: the server's SESSION_CAPABILITY may carry a nil RPID.
            psrp_message_for(
                uuid::Uuid::nil(),
                protocol::MT_SESSION_CAPABILITY,
                uuid::Uuid::nil(),
                &format!(
                    "<Obj RefId=\"0\"><MS><S N=\"protocolversion\">{}</S>\
                       <S N=\"PSVersion\">2.0</S><S N=\"SerializationVersion\">1.1.0.1</S>\
                     </MS></Obj>",
                    if guard.faults.protocol_2_2 { "2.2" } else { "2.3" }
                )
            ),
            psrp_message_for(
                rpid,
                protocol::MT_RUNSPACEPOOL_STATE,
                uuid::Uuid::nil(),
                "<Obj RefId=\"0\"><MS><I32 N=\"RunspaceState\">2</I32></MS></Obj>"
            )
        );
    }
    if guard.pipeline_pid.is_none() {
        guard.violations.push("Receive: command Receive before any pipeline".into());
        return "<rsp:ReceiveResponse/>".to_string();
    }
    if !guard.pipeline_complete {
        // A real server keeps waiting for the missing END fragment and
        // never starts the pipeline.
        guard.violations.push("Receive: CREATE_PIPELINE never received its END fragment".into());
        return "<rsp:ReceiveResponse/>".to_string();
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
                        guard.pipeline_pid.unwrap_or_else(uuid::Uuid::nil),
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
            let stdout_streams = if guard.faults.output_objects.is_empty() {
                format!(
                    "<rsp:Stream Name=\"stdout\" CommandId=\"{command_id}\">{}</rsp:Stream>",
                    psrp_message_for(
                        rpid,
                        protocol::MT_PIPELINE_OUTPUT,
                        pid,
                        &format!("<S>hello</S><S>world</S>{}", "<S>x</S>".repeat(guard.faults.extra_outputs))
                    )
                )
            } else {
                guard
                    .faults
                    .output_objects
                    .iter()
                    .map(|object| {
                        format!(
                            "<rsp:Stream Name=\"stdout\" CommandId=\"{command_id}\">{}</rsp:Stream>",
                            psrp_message_for(rpid, protocol::MT_PIPELINE_OUTPUT, pid, &format!("<S>{object}</S>"))
                        )
                    })
                    .collect::<String>()
            };
            format!(
                "<rsp:ReceiveResponse>\
                   {stdout_streams}\
                   <rsp:Stream Name=\"stderr\" CommandId=\"{command_id}\">{}</rsp:Stream>\
                   <rsp:Stream Name=\"stdout\" CommandId=\"{command_id}\">{}</rsp:Stream>\
                   <rsp:CommandState State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done\" CommandId=\"{command_id}\">\
                     <rsp:ExitCode>3</rsp:ExitCode>\
                   </rsp:CommandState>\
                 </rsp:ReceiveResponse>",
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

/// Cancellation Signals and session cleanup run in background tasks
/// (`cancel()` never waits for them), so tests poll the counter instead of
/// asserting synchronously.
async fn wait_for_count(counter: &AtomicUsize, expected: usize) {
    for _ in 0..100 {
        if counter.load(Ordering::SeqCst) >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("counter did not reach {expected}");
}

/// Every pipeline object is its own line, as on a PowerShell console
/// (#782): three objects without a trailing newline are three lines, in
/// `run` and in `run_streaming`, and the status record still parses.
#[tokio::test]
async fn mock_stdout_objects_each_end_a_line() {
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.output_objects = vec!["AJRouter", "ALG", "AppIDSvc"]);
    let executor = server.executor(WinrmAuth::Basic, true, 30);

    let result = executor.run("Get-Service").await.expect("command succeeds");
    assert_eq!(result.stdout, "AJRouter\nALG\nAppIDSvc\n");
    assert_eq!(result.exit_code, Some(3), "the status record still parses");
    assert_eq!(result.cwd.as_deref(), Some("C:\\dir"));

    let mut events = executor.run_streaming("Get-Service").await.expect("streaming");
    let mut streamed = String::new();
    while let Some(event) = events.recv().await {
        if let StreamEvent::Stdout(text) = event {
            streamed.push_str(&text);
        }
    }
    assert_eq!(streamed, "AJRouter\nALG\nAppIDSvc\n");
    server.assert_no_violations();
}

/// An object that already ends its line — `Out-String` output — gets no
/// extra empty line (#782).
#[tokio::test]
async fn mock_stdout_object_with_its_own_newline_is_not_doubled() {
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| {
        faults.output_objects = vec!["Name  Length_x000D__x000A_a.log 10_x000D__x000A_", "tail"]
    });
    let executor = server.executor(WinrmAuth::Basic, true, 30);

    let result = executor.run("Get-ChildItem | Out-String").await.expect("command succeeds");
    assert_eq!(result.stdout, "Name  Length\r\na.log 10\r\ntail\n");
    server.assert_no_violations();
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

/// A cancel abandons a Receive the server is still holding (#777) instead
/// of waiting out its `OperationTimeout`. `Mode::Timeout` keeps each Receive
/// open for its full wait whatever a Signal does — as a sealed NTLM/Kerberos
/// session does when the Signal is queued behind the Receive.
#[tokio::test]
async fn mock_cancel_abandons_a_held_receive_and_cleans_up_with_a_fresh_client() {
    let server = MockServer::start(Mode::Timeout).await;
    let executor = server.executor(WinrmAuth::Basic, true, 60);

    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 600").await })
    };
    wait_for_count(&server.counters.receive, 2).await; // pool + command Receive
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let cancelled_at = std::time::Instant::now();
    executor.cancel().await.expect("cancel accepted");

    let error = tokio::time::timeout(std::time::Duration::from_secs(3), running)
        .await
        .expect("the run ends in seconds, not after the held Receive")
        .unwrap()
        .expect_err("a cancelled command errors");
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(cancelled_at.elapsed() < std::time::Duration::from_secs(3));
    // The held Receive is still open on the server; Signal and Delete
    // reached it anyway, from a client of their own.
    wait_for_count(&server.counters.signal, 1).await;
    wait_for_count(&server.counters.delete, 1).await;
    {
        let shared = server.shared.lock().unwrap_or_else(|p| p.into_inner());
        let id_of = |operation: &str| {
            shared
                .session_ids
                .iter()
                .find(|(op, _)| *op == operation)
                .map(|(_, id)| id.clone())
                .unwrap_or_else(|| panic!("no {operation} recorded"))
        };
        let session = id_of("Create");
        assert_ne!(id_of("Signal"), session, "the Signal waits on no session request");
        assert_ne!(id_of("Delete"), session, "the Delete waits on no session request");
        assert_eq!(id_of("Signal"), id_of("Delete"), "one cleanup client, Signal then Delete");
    }

    // The next command runs in a new session, not the abandoned one.
    server.set_mode(Mode::Success);
    executor.run("Get-Date").await.expect("next command runs");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2);
    let violations = &server.shared.lock().unwrap_or_else(|p| p.into_inner()).violations;
    assert!(violations.is_empty(), "wire violations: {violations:?}");
}

/// A password source that answers once and then fails, like a keyring that
/// became unavailable after the session opened.
struct OnceSecret {
    calls: AtomicUsize,
}

impl filar_core::SecretProvider for OnceSecret {
    fn get(&self, _name: &str) -> filar_core::Result<String> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok("test-password".into())
        } else {
            Err(filar_core::CoreError::Other("credential store unavailable".into()))
        }
    }

    fn secret_names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Cleanup after a cancel authenticates with the password the session
/// opened with (review of #777): a source that stopped answering must not
/// leave the pipeline running on the host.
#[tokio::test]
async fn mock_cancel_cleanup_does_not_ask_the_password_source_again() {
    let server = MockServer::start(Mode::Timeout).await;
    let secret = Arc::new(OnceSecret {
        calls: AtomicUsize::new(0),
    });
    let executor = WinrmExecutor::new(
        server.target(WinrmAuth::Basic, true, 60),
        secret.clone() as Arc<dyn filar_core::SecretProvider>,
    )
    .expect("valid target");

    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 600").await })
    };
    wait_for_count(&server.counters.receive, 2).await;
    executor.cancel().await.expect("cancel accepted");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), running)
        .await
        .expect("the run ends in seconds");

    wait_for_count(&server.counters.signal, 1).await;
    wait_for_count(&server.counters.delete, 1).await;
    assert_eq!(
        secret.calls.load(Ordering::SeqCst),
        1,
        "the source is read once, when the session opens"
    );
}

/// The same for a streaming run: the consumer sees the run end promptly.
#[tokio::test]
async fn mock_cancel_abandons_a_held_receive_in_a_streaming_run() {
    let server = MockServer::start(Mode::Timeout).await;
    let executor = server.executor(WinrmAuth::Basic, true, 60);

    let mut events = executor
        .run_streaming("Start-Sleep 600")
        .await
        .expect("streaming starts");
    wait_for_count(&server.counters.receive, 2).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    executor.cancel().await.expect("cancel accepted");

    let exit = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(event) = events.recv().await {
            if let StreamEvent::Exit(code) = event {
                return code;
            }
        }
        panic!("the stream closed without an exit event");
    })
    .await
    .expect("the streaming run ends in seconds");
    assert_eq!(exit, None, "a cancelled run reports no exit code");
    wait_for_count(&server.counters.signal, 1).await;
    wait_for_count(&server.counters.delete, 1).await;
}

#[tokio::test]
async fn mock_timeout_is_bounded_by_the_command_budget() {
    // The Receive's OperationTimeout follows the remaining budget, so a
    // quiet command ends close to `timeout_secs`, not after a full HTTP
    // timeout per request (review T13).
    let server = MockServer::start(Mode::Timeout).await;
    let executor = server.executor(WinrmAuth::Basic, true, 2);
    let started = std::time::Instant::now();
    let error = executor.run("Start-Sleep 60").await.expect_err("timeout");
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_receive_operation_timeout_fault_is_retried() {
    // WSMan reports the Receive operation timeout as an HTTP 500 SOAP fault;
    // polling continues without resending Command (review T22).
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.quiet_receives = 2);
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let result = executor.run("Get-Item .").await.expect("quiet command completes");
    assert_eq!(result.exit_code, Some(3));
    assert_eq!(server.counters.command.load(Ordering::SeqCst), 1);
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_receive_unauthorized_keeps_access_denied() {
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.receive_unauthorized = true);
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let error = executor.run("whoami").await.expect_err("401 during Receive");
    assert!(matches!(error, filar_core::CoreError::AccessDenied(_)), "{error:?}");
}

#[tokio::test]
async fn mock_cancel_during_dispatch_signals_and_does_not_leak() {
    // A cancel that lands while Command is in flight must signal the
    // command as soon as its id is known, and must not cancel the next
    // command (review T12/T31/T32).
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    // Open the session first so the cancel lands in Command, not in Create.
    executor.run("Get-Item .").await.expect("warm-up");
    server.configure(|faults| faults.hold_command = true);
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 60").await })
    };
    server.command_entered().await;
    executor.cancel().await.expect("cancel accepted");
    server.release_command();
    let error = running.await.unwrap().expect_err("cancelled during dispatch");
    assert!(error.to_string().contains("cancelled during dispatch"), "{error}");
    wait_for_count(&server.counters.signal, 1).await;

    server.configure(|faults| faults.hold_command = false);
    executor.run("Get-Item .").await.expect("next command is not cancelled");
    // A stopped command retires its session (#710): the runspace may hold
    // the stopped command's secrets or half-done state.
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2, "fresh session after a cancel");
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_cancel_during_failed_dispatch_does_not_cancel_next_command() {
    // Review T33: a cancel parked while Command fails must be cleared.
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    executor.run("Get-Item .").await.expect("warm-up");
    server.configure(|faults| {
        faults.hold_command = true;
        faults.command_fault = true;
    });
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("whoami").await })
    };
    server.command_entered().await;
    executor.cancel().await.expect("cancel accepted");
    server.release_command();
    let error = running.await.unwrap().expect_err("dispatch failed");
    assert!(error.to_string().contains("indeterminate"), "{error}");

    server.configure(|faults| *faults = Default::default());
    executor.run("Get-Item .").await.expect("next command runs");
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_dropped_run_clears_registration_and_retires_session() {
    // Review T34/T4: dropping the run future mid-dispatch must not leave a
    // registration behind that a later idle cancel could act on, and the
    // possibly-desynchronised session is retired.
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    executor.run("Get-Item .").await.expect("warm-up");
    server.configure(|faults| faults.hold_command = true);
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 60").await })
    };
    server.command_entered().await;
    running.abort();
    let _ = running.await;
    executor.cancel().await.expect("idle cancel is a no-op");
    wait_for_count(&server.counters.delete, 1).await;

    server.configure(|faults| faults.hold_command = false);
    // The held Command of the deleted shell resumes after the new shell
    // exists; it must not disturb the new session (review T50).
    server.release_command();
    executor.run("Get-Item .").await.expect("next command runs on a new session");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2);
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_cancel_right_after_run_streaming_stops_dispatch() {
    // Review T42: on the current-thread test runtime the worker has not been
    // polled yet when cancel() runs; the cancel must still prevent dispatch.
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let mut events = executor.run_streaming("Start-Sleep 60").await.expect("streaming");
    executor.cancel().await.expect("cancel accepted");
    let mut exit = Some(0);
    while let Some(event) = events.recv().await {
        if let StreamEvent::Exit(code) = event {
            exit = code;
        }
    }
    assert_eq!(exit, None, "cancelled run reports no exit code");
    assert_eq!(server.counters.command.load(Ordering::SeqCst), 0, "no Command was sent");
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_failed_signal_retires_session_after_cancel() {
    // Review T43: if the stop cannot be confirmed, the next command must not
    // queue behind the old pipeline in the single-runspace pool.
    let server = MockServer::start(Mode::Cancel).await;
    server.configure(|faults| faults.signal_fault = true);
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 60").await })
    };
    wait_for_count(&server.counters.receive, 3).await;
    executor.cancel().await.expect("cancel accepted");
    running.await.unwrap().expect_err("cancelled");
    // The Signal runs in the background: let it reach the mock (and fail)
    // before the fault is switched off.
    wait_for_count(&server.counters.signal, 1).await;

    server.set_mode(Mode::Success);
    server.configure(|faults| faults.signal_fault = false);
    executor.run("Get-Item .").await.expect("fresh session");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2, "session retired");
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_cancel_retires_the_runspace_it_stopped() {
    // #710: a stopped pipeline skips the wrapper's secret cleanup, so its
    // runspace is never reused — Signal first, then the shell is deleted,
    // and the next command opens a fresh session.
    let server = MockServer::start(Mode::Cancel).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Start-Sleep 60").await })
    };
    wait_for_count(&server.counters.receive, 3).await;
    executor.cancel().await.expect("cancel accepted");
    running.await.unwrap().expect_err("cancelled");
    wait_for_count(&server.counters.delete, 1).await;
    assert_eq!(server.counters.signal.load(Ordering::SeqCst), 1);

    server.set_mode(Mode::Success);
    executor.run("Get-Item .").await.expect("fresh session");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2);
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_set_cwd_during_run_is_not_overwritten() {
    // Review T44: a set_cwd issued while a command runs wins over the cwd
    // that command reports when it finishes.
    let server = MockServer::start(Mode::Success).await;
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    executor.run("Get-Item .").await.expect("warm-up");
    server.configure(|faults| faults.hold_command = true);
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Get-Item .").await })
    };
    server.command_entered().await;
    executor.set_cwd("D:\\newer").await.expect("set_cwd");
    server.release_command();
    let result = running.await.unwrap().expect("run completes");
    assert_eq!(result.cwd.as_deref(), Some("C:\\dir"), "the run reports its own cwd");
    assert_eq!(executor.current_cwd().await.as_deref(), Some("D:\\newer"));
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_undrained_stream_still_times_out_and_frees_executor() {
    // Review T45: a consumer that stops draining must not block the deadline
    // or keep the execution permit.
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.extra_outputs = 200);
    let executor = server.executor(WinrmAuth::Basic, true, 2);
    let _events = executor.run_streaming("Get-ChildItem").await.expect("streaming");
    // Never read `_events`: the 64-event buffer fills up.
    let started = std::time::Instant::now();
    loop {
        match executor.run("Get-Item .").await {
            Ok(_) => break,
            Err(error) if error.to_string().contains("already running") => {
                assert!(started.elapsed() < std::time::Duration::from_secs(8), "executor stayed busy");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => panic!("unexpected error: {error}"),
        }
    }
    wait_for_count(&server.counters.signal, 1).await;
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_receiver_dropped_during_quiet_receive_stops_command() {
    // Review T45: closure is noticed while a Receive is pending, not only at
    // the next send.
    let server = MockServer::start(Mode::Timeout).await;
    let executor = server.executor(WinrmAuth::Basic, true, 60);
    let events = executor.run_streaming("Start-Sleep 600").await.expect("streaming");
    wait_for_count(&server.counters.receive, 2).await;
    drop(events);
    wait_for_count(&server.counters.signal, 1).await;
    server.set_mode(Mode::Success);
    let started = std::time::Instant::now();
    loop {
        match executor.run("Get-Item .").await {
            Ok(_) => break,
            Err(error) if error.to_string().contains("already running") => {
                assert!(started.elapsed() < std::time::Duration::from_secs(8), "executor stayed busy");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => panic!("unexpected error: {error}"),
        }
    }
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2, "abandoned session retired");
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_protocol_2_2_server_gets_a_2_2_pipeline() {
    // Review T47: SESSION_CAPABILITY with a nil RPID must still set the
    // negotiated version; a 2.2 server must not receive MergeInformation.
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.protocol_2_2 = true);
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    executor.run("Get-Item .").await.expect("command succeeds");
    assert!(!server.last_pipeline_payload().contains("MergeInformation"));
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_open_dropped_during_negotiation_deletes_the_shell() {
    // Review T47: a run dropped after Create but before the pool opened
    // must not leak the shell.
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.hold_pool_receive = true);
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let running = {
        let executor = executor.clone();
        tokio::spawn(async move { executor.run("Get-Item .").await })
    };
    server.command_entered().await;
    running.abort();
    let _ = running.await;
    wait_for_count(&server.counters.delete, 1).await;
    server.release_command();
    assert_eq!(server.counters.command.load(Ordering::SeqCst), 0);
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_unreadable_command_id_retires_session() {
    // Review T20: no usable command id means the pipeline may be running
    // unaddressed — indeterminate, and the session is not reused.
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| faults.omit_command_id = true);
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let error = executor.run("whoami").await.expect_err("bad command id");
    assert!(error.to_string().contains("indeterminate"), "{error}");
    server.configure(|faults| faults.omit_command_id = false);
    executor.run("Get-Item .").await.expect("fresh session");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2);
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_send_fault_with_failed_signal_retires_session() {
    // Review T21: a continuation Send fails, the cleanup Signal fails too —
    // the session must not be reused.
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| {
        faults.send_fault = true;
        faults.signal_fault = true;
    });
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let big = format!("Write-Output '{}'", "x".repeat(48 * 1024));
    let error = executor.run(&big).await.expect_err("send fault");
    assert!(error.to_string().contains("indeterminate"), "{error}");
    assert_eq!(server.counters.signal.load(Ordering::SeqCst), 1, "cleanup Signal attempted");
    server.configure(|faults| *faults = Default::default());
    executor.run("Get-Item .").await.expect("fresh session");
    assert_eq!(server.counters.create.load(Ordering::SeqCst), 2);
    server.assert_no_violations();
}

#[tokio::test]
async fn mock_failed_pool_open_deletes_shell_and_keeps_error() {
    // Review T19: the shell from Create is deleted when the pool refuses to
    // open, and a failing Delete does not replace the original error.
    let server = MockServer::start(Mode::Success).await;
    server.configure(|faults| {
        faults.pool_refuses = true;
        faults.delete_fault = true;
    });
    let executor = server.executor(WinrmAuth::Basic, true, 30);
    let error = executor.run("whoami").await.expect_err("pool refused");
    assert!(error.to_string().contains("refused to open"), "{error}");
    assert_eq!(server.counters.delete.load(Ordering::SeqCst), 1);
    assert_eq!(server.counters.command.load(Ordering::SeqCst), 0);
    server.assert_no_violations();
}

#[test]
fn mock_validation_reads_selectors_only_from_the_header() {
    // Review T23: an empty header SelectorSet with the ShellId elsewhere is
    // a wire violation.
    let shell = uuid::Uuid::new_v4();
    let shared = Shared {
        shells: vec![shell],
        ..Shared::default()
    };
    let misplaced = format!(
        "<s:Envelope><s:Header><wsman:SelectorSet></wsman:SelectorSet></s:Header>\
         <s:Body><wsman:Selector Name=\"ShellId\">{shell}</wsman:Selector><rsp:Receive/></s:Body></s:Envelope>"
    );
    assert!(validate_operation(&misplaced, &shared, "Receive").is_err());
    let proper = format!(
        "<s:Envelope><s:Header><wsman:SelectorSet><wsman:Selector Name=\"ShellId\">{shell}</wsman:Selector>\
         </wsman:SelectorSet></s:Header><s:Body><rsp:Receive/></s:Body></s:Envelope>"
    );
    assert!(validate_operation(&proper, &shared, "Receive").is_ok());
}

#[tokio::test]
async fn read_only_powershell_gate_wraps_the_winrm_executor() {
    // #709: the same wrapping order as SSH — secret layer on top, the
    // read-only gate under it, the WinRM executor at the bottom.
    use crate::{ReadOnlyExecutor, SecretSubstitutingExecutor, ShellSyntax};
    let server = MockServer::start(Mode::Success).await;
    let winrm: Arc<dyn CommandExecutor> = Arc::new(server.executor(WinrmAuth::Basic, true, 30));
    let provider = filar_core::StaticSecretProvider::new();
    provider.insert("$FILAR_SECRET_1", "s3cret-709");
    let gated = SecretSubstitutingExecutor::new(
        Arc::new(ReadOnlyExecutor::powershell(winrm)),
        Arc::new(provider),
    )
    .with_syntax(ShellSyntax::PowerShell);

    let result = gated.run("Get-Item . | Format-List").await.expect("read-only command runs");
    assert_eq!(result.exit_code, Some(3));
    assert_eq!(server.counters.command.load(Ordering::SeqCst), 1);

    let error = gated.run("Remove-Item C:\\temp\\x").await.expect_err("write refused");
    assert!(error.to_string().contains("read-only policy"), "{error}");
    // The secret prelude is an assignment: on a read-only target the gate
    // refuses it, and the refusal text never carries the value.
    let error = gated
        .run("Get-ChildItem $FILAR_SECRET_1")
        .await
        .expect_err("secret prelude refused");
    assert!(!error.to_string().contains("s3cret-709"), "{error}");
    assert_eq!(
        server.counters.command.load(Ordering::SeqCst),
        1,
        "refused commands never reach the target"
    );
    server.assert_no_violations();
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
