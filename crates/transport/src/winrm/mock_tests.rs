//! Mock-server tests for the WinRM executor (#708).
//!
//! A self-signed TLS WSMan server answers just enough of the protocol to
//! exercise the real client end to end: shell Create, pool Command, PSRP
//! SESSION_CAPABILITY / INIT_RUNSPACEPOOL over Send, Receive with PSRP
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
    receive: AtomicUsize,
    signal: AtomicUsize,
    delete: AtomicUsize,
}

/// Mutable mock state shared across connections.
#[derive(Debug)]
struct Shared {
    mode: Mode,
    /// SESSION_CAPABILITY received from the client (starts pool open).
    capability_sent: bool,
    /// INIT_RUNSPACEPOOL received from the client (completes pool open).
    init_sent: bool,
    /// Runspace pool id chosen by the client; every server PSRP message
    /// must echo it (the client strictly filters by it).
    rpid: Option<uuid::Uuid>,
    /// Marker extracted from the CREATE_PIPELINE script.
    marker: Option<String>,
    /// Pipeline id from the most recent CREATE_PIPELINE.
    pipeline_pid: Option<uuid::Uuid>,
    /// Whether a Signal arrived (Cancel mode advances to Stopped).
    signalled: bool,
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
            capability_sent: false,
            init_sent: false,
            rpid: None,
            marker: None,
            pipeline_pid: None,
            signalled: false,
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

/// Extract the first `<rsp:Stream ...>BASE64</rsp:Stream>` payload.
fn stream_payload(xml: &str) -> Option<String> {
    let start = xml.find("<rsp:Stream")?;
    let rest = &xml[start..];
    let close = rest.find('>')?;
    let payload = &rest[close + 1..];
    let end = payload.find("</rsp:Stream>")?;
    Some(payload[..end].to_string())
}

/// Decode a PSRP Send payload into (message type, rpid, pid, payload bytes).
fn parse_psrp_send(xml: &str) -> Option<(u32, uuid::Uuid, uuid::Uuid, Vec<u8>)> {
    use base64::Engine;
    let encoded = stream_payload(xml)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    if bytes.len() < 40 {
        return None;
    }
    let message_type = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let rpid = uuid::Uuid::from_bytes_le(bytes[8..24].try_into().ok()?);
    let pid = uuid::Uuid::from_bytes_le(bytes[24..40].try_into().ok()?);
    Some((message_type, rpid, pid, bytes[40..].to_vec()))
}

/// Build the base64 the mock puts into one `<rsp:Stream>`: a complete PSRP
/// message (40-byte header, destination CLIENT + single fragment).
fn psrp_message_for(rpid: uuid::Uuid, message_type: u32, pid: uuid::Uuid, xml: &str) -> String {
    use base64::Engine;
    let payload = xml.as_bytes();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&1u32.to_le_bytes()); // destination CLIENT
    bytes.extend_from_slice(&message_type.to_le_bytes());
    bytes.extend_from_slice(&rpid.to_bytes_le());
    bytes.extend_from_slice(&pid.to_bytes_le());
    bytes.extend_from_slice(&1u64.to_be_bytes()); // object id
    bytes.extend_from_slice(&0u64.to_be_bytes()); // fragment id
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.push(0x03); // start | end
    bytes.extend_from_slice(payload);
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
            let shell_id = uuid::Uuid::new_v4();
            write_response(&mut stream, 200, &soap(&format!("<rsp:Shell ShellId=\"{shell_id}\"/>"))).await;
        } else if request.contains("shell/Command") {
            counters.command.fetch_add(1, Ordering::SeqCst);
            let command_id = uuid::Uuid::new_v4();
            write_response(
                &mut stream,
                200,
                &soap(&format!("<rsp:CommandResponse CommandId=\"{command_id}\"/>")),
            )
            .await;
        } else if request.contains("shell/Send") {
            handle_send(&request, &shared);
            write_response(&mut stream, 200, &soap("<rsp:SendResponse/>")).await;
        } else if request.contains("shell/Receive") {
            counters.receive.fetch_add(1, Ordering::SeqCst);
            let body = handle_receive(&shared);
            write_response(&mut stream, 200, &soap(&body)).await;
        } else if request.contains("shell/Signal") {
            counters.signal.fetch_add(1, Ordering::SeqCst);
            shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .signalled = true;
            write_response(&mut stream, 200, &soap("<rsp:SignalResponse/>")).await;
        } else if request.contains(protocol::ACTION_DELETE) {
            counters.delete.fetch_add(1, Ordering::SeqCst);
            write_response(&mut stream, 200, &soap("<rsp:DeleteResponse/>")).await;
        } else {
            write_response(&mut stream, 500, &soap("<s:Fault><s:Reason><s:Text>unknown action</s:Text></s:Reason></s:Fault>")).await;
        }
    }
}

fn handle_send(request: &str, shared: &Arc<Mutex<Shared>>) {
    let Some((message_type, rpid, pid, payload)) = parse_psrp_send(request) else {
        return;
    };
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    match message_type {
        protocol::MT_SESSION_CAPABILITY => {
            guard.capability_sent = true;
            guard.rpid = Some(rpid);
        }
        protocol::MT_INIT_RUNSPACEPOOL => {
            guard.init_sent = true;
        }
        protocol::MT_CREATE_PIPELINE => {
            guard.pipeline_pid = Some(pid);
            // The invocation script embeds the unique status marker; extract
            // it so Receive can emit the status record line.
            let script = String::from_utf8_lossy(&payload);
            if let Some(start) = script.find("__FILAR_") {
                let tail = &script[start..];
                // Skip the "__FILAR_" prefix itself when looking for the
                // closing "__" after the uuid.
                if let Some(end) = tail[8..].find("__") {
                    guard.marker = Some(tail[..8 + end + 2].to_string());
                }
            }
        }
        _ => {}
    }
    let _ = rpid;
}

fn handle_receive(shared: &Arc<Mutex<Shared>>) -> String {
    let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
    let rpid = guard.rpid.unwrap_or_else(uuid::Uuid::nil);
    if !guard.capability_sent {
        // The client always Sends SESSION_CAPABILITY before its first
        // Receive; anything else is out of contract.
        return "<rsp:ReceiveResponse/>".to_string();
    }
    if !guard.init_sent {
        // Pool open: capability echo + pool Opened.
        return format!(
            "<rsp:ReceiveResponse>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
             </rsp:ReceiveResponse>",
            psrp_message_for(
                rpid,
                protocol::MT_SESSION_CAPABILITY,
                uuid::Uuid::nil(),
                "<Obj RefId=\"0\"><MS><S N=\"protocolversion\">2.3</S><S N=\"PSVersion\">5.1</S></MS></Obj>"
            ),
            psrp_message_for(
                rpid,
                protocol::MT_RUNSPACEPOOL_STATE,
                uuid::Uuid::nil(),
                "<Obj RefId=\"0\"><MS><I32 N=\"RunspaceState\">2</I32></MS></Obj>"
            ),
        );
    }
    if guard.pipeline_pid.is_none() {
        // Pool init acknowledgement (INIT_RUNSPACEPOOL was Send, not
        // created a pipeline yet).
        return format!(
            "<rsp:ReceiveResponse>\
               <rsp:Stream Name=\"stdout\">{}</rsp:Stream>\
             </rsp:ReceiveResponse>",
            psrp_message_for(
                rpid,
                protocol::MT_RUNSPACEPOOL_INIT_DATA,
                uuid::Uuid::nil(),
                "<Obj RefId=\"0\"><MS><I32 N=\"MinRunspaces\">1</I32><I32 N=\"MaxRunspaces\">1</I32></MS></Obj>"
            ),
        );
    }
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
                "<rsp:ReceiveResponse>\
                   <rsp:CommandState State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Running\"\
                     CommandId=\"00000000-0000-0000-0000-000000000000\"/>\
                 </rsp:ReceiveResponse>"
                    .to_string()
            }
        }
        Mode::Success | Mode::AuthFailure => {
            let pid = guard.pipeline_pid.unwrap_or_else(uuid::Uuid::nil);
            let status_line = guard
                .marker
                .clone()
                .map(|marker| {
                    use base64::Engine;
                    let record = base64::engine::general_purpose::STANDARD
                        .encode("True|3|C:\\dir");
                    format!("{marker}{record}__END__")
                })
                .unwrap_or_default();
            format!(
                "<rsp:ReceiveResponse>\
                   <rsp:Stream Name=\"stdout\" CommandId=\"{pid}\">{}</rsp:Stream>\
                   <rsp:Stream Name=\"stderr\" CommandId=\"{pid}\">{}</rsp:Stream>\
                   <rsp:Stream Name=\"stdout\" CommandId=\"{pid}\">{}</rsp:Stream>\
                   <rsp:CommandState State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done\" CommandId=\"{pid}\">\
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
