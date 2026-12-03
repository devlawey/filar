//! WSMan/PSRP wire codec for the WinRM executor (#708).
//!
//! This module is pure parsing/encoding: no I/O, no authentication. It
//! understands enough of [MS-WSMV] and [MS-PSRP] to drive one persistent
//! runspace pool over one persistent shell:
//!
//! - WSMan SOAP envelopes for Create / Command / Receive / Signal / Delete.
//! - PSRP message framing (40-byte header, [MS-PSRP] 2.2.1) and fragment
//!   reassembly (21-byte fragment header, [MS-PSRP] 2.2.2.1) with strict
//!   duplicate / out-of-order / truncation checks.
//! - CLIXML text decoding (`_xHHHHHH_` escapes, including surrogate pairs).
//!
//! Identity checks are deliberately strict: every PSRP message is verified
//! against the runspace pool id (and, for pipeline output, the pipeline id)
//! we expect; anything else is dropped rather than attributed to the running
//! command.

use base64::Engine;
use filar_core::{CoreError, Result};
use quick_xml::events::BytesStart;
use quick_xml::Reader;
use uuid::Uuid;

/// Hard limits that keep a hostile or broken peer from exhausting memory.
const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
const MAX_XML_NODES: usize = 100_000;
const MAX_XML_DEPTH: usize = 128;
const MAX_FRAGMENTS: usize = 32_768;
const MAX_PSRP_MESSAGE: usize = 16 * 1024 * 1024;

// PSRP message types ([MS-PSRP] 2.2.1) used by this executor.
pub(crate) const MT_SESSION_CAPABILITY: u32 = 0x0001_0002;
pub(crate) const MT_INIT_RUNSPACEPOOL: u32 = 0x0001_0004;
pub(crate) const MT_CREATE_PIPELINE: u32 = 0x0002_1006;
pub(crate) const MT_RUNSPACEPOOL_STATE: u32 = 0x0002_1005;
pub(crate) const MT_RUNSPACEPOOL_INIT_DATA: u32 = 0x0002_100B;
pub(crate) const MT_APPLICATION_PRIVATE_DATA: u32 = 0x0002_1009;
pub(crate) const MT_END_OF_PIPELINE_INPUT: u32 = 0x0004_1003;
pub(crate) const MT_PIPELINE_OUTPUT: u32 = 0x0004_1004;
pub(crate) const MT_ERROR_RECORD: u32 = 0x0004_1005;
pub(crate) const MT_PIPELINE_STATE: u32 = 0x0004_1006;

/// PSRP destination: server (client → server messages).
pub(crate) const DEST_SERVER: u32 = 2;

// RunspacePool / pipeline states ([MS-PSRP] 2.2.2.9 / 2.2.2.21).
pub(crate) const RUNSPACE_OPENED: i32 = 2;
pub(crate) const RUNSPACE_BROKEN: i32 = 5;
pub(crate) const PIPELINE_STOPPED: i32 = 3;
pub(crate) const PIPELINE_COMPLETED: i32 = 4;
pub(crate) const PIPELINE_FAILED: i32 = 5;

/// Length of the PSRP message header ([MS-PSRP] 2.2.1).
const PSRP_HEADER_LEN: usize = 40;
/// Length of the PSRP fragment header ([MS-PSRP] 2.2.2.1).
const FRAGMENT_HEADER_LEN: usize = 21;

#[cfg(test)]
const FRAGMENT_FLAG_START: u8 = 0x01;
const FRAGMENT_FLAG_END: u8 = 0x02;

fn protocol_error(message: impl Into<String>) -> CoreError {
    CoreError::Other(format!("WinRM protocol error: {}", message.into()))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

// ---------------------------------------------------------------------------
// PSRP message framing
// ---------------------------------------------------------------------------

/// Build a PSRP message: 40-byte header + CLIXML payload ([MS-PSRP] 2.2.1).
///
/// Header layout: destination u32 LE, message type u32 LE, runspace pool id
/// (16 bytes), pipeline id (16 bytes) — both in .NET GUID byte order — then
/// the payload. Messages targeted at the runspace pool use a nil pipeline id.
pub(crate) fn psrp_message(message_type: u32, rpid: Uuid, pid: Uuid, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PSRP_HEADER_LEN + payload.len());
    out.extend_from_slice(&DEST_SERVER.to_le_bytes());
    out.extend_from_slice(&message_type.to_le_bytes());
    out.extend_from_slice(&rpid.to_bytes_le());
    out.extend_from_slice(&pid.to_bytes_le());
    out.extend_from_slice(payload);
    out
}

/// Wrap a PSRP message in a single fragment (21-byte fragment header,
/// [MS-PSRP] 2.2.2.1). Fragment header fields are big-endian.
#[cfg(test)]
pub(crate) fn psrp_single_fragment(object_id: u64, message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(message.len() + FRAGMENT_HEADER_LEN);
    out.extend_from_slice(&object_id.to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes()); // fragment id 0
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.push(FRAGMENT_FLAG_START | FRAGMENT_FLAG_END);
    out.extend_from_slice(message);
    out
}

/// Reassembles fragmented PSRP messages from WSMan `Stream` chunks.
///
/// Each chunk decodes to one or more complete PSRP messages; a message whose
/// fragments do not all fit in one chunk is split by the server across
/// several chunks. Reassembly is strict: duplicate fragments, fragment id
/// gaps at end-of-message, mixing object ids, or excessive fragment counts
/// are all protocol errors rather than silent corruption.
pub(crate) struct Defragmenter {
    object_id: Option<u64>,
    /// 40-byte PSRP message header, identical across the fragments of one
    /// object; stored from the first fragment and prepended on reassembly.
    header: Option<[u8; PSRP_HEADER_LEN]>,
    /// fragment id -> fragment payload (message body bytes after the
    /// fragment header, i.e. PSRP message slices).
    fragments: std::collections::BTreeMap<u64, Vec<u8>>,
    end_fragment: Option<u64>,
    pushed: usize,
}

impl Defragmenter {
    pub(crate) fn new() -> Self {
        Self {
            object_id: None,
            header: None,
            fragments: std::collections::BTreeMap::new(),
            end_fragment: None,
            pushed: 0,
        }
    }

    /// Feed one decoded PSRP message (header + one fragment).
    pub(crate) fn push_message(&mut self, message: &[u8]) -> Result<()> {
        if message.len() < PSRP_HEADER_LEN + FRAGMENT_HEADER_LEN {
            return Err(protocol_error(format!(
                "PSRP message of {} bytes is shorter than the {}-byte header plus {}-byte fragment header",
                message.len(),
                PSRP_HEADER_LEN,
                FRAGMENT_HEADER_LEN
            )));
        }
        let fragment = &message[PSRP_HEADER_LEN..];
        let object_id = u64::from_be_bytes(fragment[0..8].try_into().expect("8 bytes"));
        let fragment_id = u64::from_be_bytes(fragment[8..16].try_into().expect("8 bytes"));
        let length = u32::from_be_bytes(fragment[16..20].try_into().expect("4 bytes")) as usize;
        let flags = fragment[20];
        let data = &fragment[FRAGMENT_HEADER_LEN..];
        if data.len() != length {
            return Err(protocol_error(format!(
                "PSRP fragment {fragment_id} declares {length} bytes but carries {}",
                data.len()
            )));
        }
        match self.object_id {
            Some(expected) if expected != object_id => {
                return Err(protocol_error(format!(
                    "PSRP fragment object id {object_id} does not match {expected}"
                )));
            }
            None => self.object_id = Some(object_id),
            _ => {}
        }
        let header: [u8; PSRP_HEADER_LEN] = message[..PSRP_HEADER_LEN].try_into().expect("40 bytes");
        match &self.header {
            Some(expected) if *expected != header => {
                return Err(protocol_error("PSRP fragment header does not match earlier fragments"));
            }
            Some(_) => {}
            None => self.header = Some(header),
        }
        if self.fragments.contains_key(&fragment_id) {
            return Err(protocol_error(format!(
                "duplicate PSRP fragment id {fragment_id}"
            )));
        }
        if let Some(end) = self.end_fragment {
            if fragment_id > end {
                return Err(protocol_error(format!(
                    "PSRP fragment id {fragment_id} exceeds end fragment id {end}"
                )));
            }
        }
        self.pushed += 1;
        if self.pushed > MAX_FRAGMENTS {
            return Err(protocol_error("PSRP fragment count exceeds limit"));
        }
        if flags & FRAGMENT_FLAG_END != 0 {
            match self.end_fragment {
                Some(end) if end != fragment_id => {
                    return Err(protocol_error(format!(
                        "conflicting PSRP end fragments {end} and {fragment_id}"
                    )));
                }
                Some(_) => {}
                None => self.end_fragment = Some(fragment_id),
            }
        }
        self.fragments.insert(fragment_id, data.to_vec());
        Ok(())
    }

    /// Returns the reassembled PSRP message once every fragment up to and
    /// including the end fragment has arrived.
    ///
    /// - `Ok(None)`: message not complete yet. In particular, an end
    ///   fragment alone cannot prove truncation — fragments arrive in id
    ///   order on the wire, so a missing first fragment means the message
    ///   is still in flight, not that it was cut.
    /// - `Ok(Some(bytes))`: complete message (40-byte header + reassembled
    ///   payload), consumed.
    /// - `Err`: the first fragment and the end fragment are both known but
    ///   a fragment in the middle is missing, or a fragment arrived beyond
    ///   the end.
    pub(crate) fn take_complete(&mut self) -> Result<Option<Vec<u8>>> {
        let end = match self.end_fragment {
            Some(end) => end,
            None => return Ok(None),
        };
        if !self.fragments.contains_key(&0) {
            return Ok(None);
        }
        let mut out = self.header.take().unwrap_or([0u8; PSRP_HEADER_LEN]).to_vec();
        for id in 0..=end {
            match self.fragments.remove(&id) {
                Some(data) => out.extend_from_slice(&data),
                None => {
                    return Err(protocol_error(format!(
                        "truncated PSRP message: fragment {id} of {end} is missing"
                    )));
                }
            }
        }
        if let Some((&beyond, _)) = self.fragments.iter().next() {
            return Err(protocol_error(format!(
                "PSRP fragment {beyond} arrived after the end fragment {end}"
            )));
        }
        self.end_fragment = None;
        self.object_id = None;
        if out.len() > MAX_PSRP_MESSAGE {
            return Err(protocol_error("reassembled PSRP message exceeds 16 MiB limit"));
        }
        Ok(Some(out))
    }
}

impl Default for Defragmenter {
    fn default() -> Self {
        Self::new()
    }
}

/// Decode a base64 chunk that may contain several concatenated,
/// individually-padded base64 messages (some servers pack multiple PSRP
/// fragments into one WSMan `Stream` element, each with its own padding).
pub(crate) fn decode_base64_stream(encoded: &str) -> Result<Vec<Vec<u8>>> {
    const BASE64: base64::engine::general_purpose::GeneralPurpose = base64::engine::general_purpose::STANDARD;
    let clean: Vec<u8> = encoded.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    let mut decoded = Vec::with_capacity(clean.len() / 4 * 3);
    let mut start = 0usize;
    let mut index = 0usize;
    while index < clean.len() {
        if clean[index] == b'=' {
            let end = if clean.get(index + 1) == Some(&b'=') {
                index + 2
            } else {
                index + 1
            };
            if end > clean.len() {
                return Err(protocol_error("invalid stream base64 padding"));
            }
            decoded.extend_from_slice(
                &BASE64
                    .decode(&clean[start..end])
                    .map_err(|error| protocol_error(format!("invalid stream base64: {error}")))?,
            );
            start = end;
            index = end;
        } else {
            index += 1;
        }
    }
    if start < clean.len() {
        decoded.extend_from_slice(
            &BASE64
                .decode(&clean[start..])
                .map_err(|error| protocol_error(format!("invalid stream base64: {error}")))?,
        );
    }
    // One Stream chunk usually carries exactly one PSRP message; split into
    // individual messages so each gets its own defragmentation pass.
    split_psrp_messages(&decoded)
}

/// Split a decoded byte stream into individual PSRP messages. Each message
/// starts with a 40-byte header whose declared structure we validate by
/// walking fragment lengths; a trailing partial message is an error.
fn split_psrp_messages(mut data: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut messages = Vec::new();
    while !data.is_empty() {
        if data.len() < PSRP_HEADER_LEN + FRAGMENT_HEADER_LEN {
            return Err(protocol_error(format!(
                "trailing {} bytes after last PSRP message",
                data.len()
            )));
        }
        let mut message_len = PSRP_HEADER_LEN;
        loop {
            let header = &data[message_len..message_len + FRAGMENT_HEADER_LEN];
            let length = u32::from_be_bytes(header[16..20].try_into().expect("4 bytes")) as usize;
            let flags = header[20];
            message_len += FRAGMENT_HEADER_LEN + length;
            if message_len > data.len() {
                return Err(protocol_error("PSRP fragment length exceeds available data"));
            }
            if flags & FRAGMENT_FLAG_END != 0 {
                break;
            }
            if message_len + FRAGMENT_HEADER_LEN > data.len() {
                return Err(protocol_error("PSRP message truncated after fragment header"));
            }
        }
        messages.push(data[..message_len].to_vec());
        data = &data[message_len..];
    }
    Ok(messages)
}

// ---------------------------------------------------------------------------
// CLIXML decoding
// ---------------------------------------------------------------------------

/// Decode a CLIXML string with `_xHHHHHH_` escapes, including UTF-16
/// surrogate pairs encoded as two consecutive escapes.
pub(crate) fn decode_ps_string(value: &str) -> String {
    if !value.contains("_x") {
        return value.to_string();
    }
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(position) = rest.find("_x") {
        output.push_str(&rest[..position]);
        let candidate = &rest[position..];
        // Escape layout: _x H H H H _ (4 hex digits, [MS-PSRP] CLIXML).
        if candidate.len() >= 7
            && candidate.as_bytes()[2].is_ascii_hexdigit()
            && candidate.as_bytes().get(6) == Some(&b'_')
        {
            let code = u32::from_str_radix(&candidate[2..6], 16).ok();
            match code {
                Some(code) => {
                    // Surrogate pair: _xD83D__xDE00_ (14 chars total).
                    if (0xD800..=0xDBFF).contains(&code)
                        && candidate.len() >= 14
                        && candidate[7..].starts_with("_x")
                        && candidate.as_bytes().get(13) == Some(&b'_')
                    {
                        if let Ok(low) = u32::from_str_radix(&candidate[9..13], 16) {
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let scalar =
                                    0x1_0000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                if let Some(ch) = char::from_u32(scalar) {
                                    output.push(ch);
                                    rest = &candidate[14..];
                                    continue;
                                }
                            }
                        }
                    }
                    match char::from_u32(code) {
                        Some(ch) => {
                            output.push(ch);
                            rest = &candidate[7..];
                        }
                        None => {
                            output.push_str(&candidate[..7]);
                            rest = &candidate[7..];
                        }
                    }
                }
                None => {
                    output.push_str("_x");
                    rest = &candidate[2..];
                }
            }
        } else {
            output.push_str("_x");
            rest = &candidate[2..];
        }
    }
    output.push_str(rest);
    output
}

/// Extract text values from `<S>` / `<ToString>` elements of a PIPELINE_OUTPUT
/// payload. String arrays arrive as `<S>` children of `<LST>`; complex objects
/// carry a `<ToString>` rendering; primitive scalars arrive as their typed
/// elements whose text we also surface.
fn extract_output_text(payload: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut reader = Reader::from_str(payload);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<String> = Vec::new();
    let mut capture: Option<u8> = None; // b'S' or b'T'
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                let name = element.local_name();
                if name.as_ref() == b"S" || name.as_ref() == b"ToString" {
                    let direct_list_item = stack.last().is_some_and(|parent| parent == "LST")
                        || stack.is_empty()
                        || stack.last().is_some_and(|parent| parent == "MS");
                    let is_tostring = name.as_ref() == b"ToString";
                    if (name.as_ref() == b"S" && direct_list_item) || is_tostring {
                        capture = Some(name.as_ref()[0]);
                    }
                } else if matches!(
                    name.as_ref(),
                    b"I32" | b"I64" | b"U32" | b"U64" | b"B" | b"Db" | b"Sg" | b"DT"
                ) && (stack.last().is_some_and(|parent| parent == "LST") || stack.is_empty())
                {
                    capture = Some(b'V');
                }
                stack.push(String::from_utf8_lossy(name.as_ref()).into_owned());
            }
            Ok(quick_xml::events::Event::Text(text)) => {
                if capture.is_some() {
                    if let Ok(raw) = text.decode() {
                        let value = xml_unescape(&raw);
                        values.push(decode_ps_string(&value));
                    }
                    capture = None;
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                stack.pop();
                capture = None;
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    values
}

/// Minimal XML entity unescape for text pulled out of CLIXML payloads
/// (quick-xml only decodes entities for us when using `unescape`; raw text
/// inside elements arrives entity-encoded).
fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Extract the exception message from an ERROR_RECORD payload.
fn extract_error_text(payload: &str) -> String {
    let mut reader = Reader::from_str(payload);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<String> = Vec::new();
    let mut capture = false;
    let mut message = String::new();
    let mut fallback = String::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                let name = element.local_name();
                if name.as_ref() == b"S" {
                    let attr_message = element
                        .attributes()
                        .filter_map(|attr| attr.ok())
                        .any(|attr| attr.key.local_name().as_ref() == b"N" && attr.value.as_ref() == b"Message");
                    if attr_message || stack.last().is_some_and(|parent| parent == "LST") {
                        capture = true;
                    }
                }
                stack.push(String::from_utf8_lossy(name.as_ref()).into_owned());
            }
            Ok(quick_xml::events::Event::Text(text)) => {
                if capture {
                    if let Ok(raw) = text.decode() {
                        let decoded = xml_unescape(&raw);
                        if message.is_empty() {
                            message = decoded;
                        } else {
                            fallback.push_str(&decoded);
                            fallback.push('\n');
                        }
                    }
                    capture = false;
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                stack.pop();
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    if !message.is_empty() {
        message
    } else {
        fallback.trim_end().to_string()
    }
}

/// Extract an `<S N="name">` string value out of a small CLIXML payload.
fn extract_named_string(payload: &str, wanted_name: &str) -> Option<String> {
    let mut reader = Reader::from_str(payload);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                if element.local_name().as_ref() == b"S" {
                    let matches = element
                        .attributes()
                        .filter_map(|attr| attr.ok())
                        .any(|attr| {
                            attr.key.local_name().as_ref() == b"N"
                                && attr.value.as_ref() == wanted_name.as_bytes()
                        });
                    if matches {
                        if let Ok(quick_xml::events::Event::Text(text)) = reader.read_event() {
                            if let Ok(raw) = text.decode() {
                                return Some(decode_ps_string(&xml_unescape(&raw)));
                            }
                        }
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

/// Parse an `<I32 N="...">` value out of a small CLIXML payload.
fn extract_i32(payload: &str, wanted_name: &str) -> Option<i32> {
    let mut reader = Reader::from_str(payload);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                if element.local_name().as_ref() == b"I32" {
                    let matches = element
                        .attributes()
                        .filter_map(|attr| attr.ok())
                        .any(|attr| {
                            attr.key.local_name().as_ref() == b"N"
                                && attr.value.as_ref() == wanted_name.as_bytes()
                        });
                    if matches {
                        if let Ok(quick_xml::events::Event::Text(text)) = reader.read_event() {
                            if let Ok(raw) = text.decode() {
                                return raw.trim().parse().ok();
                            }
                        }
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Receive response parsing
// ---------------------------------------------------------------------------

/// What one WSMan Receive response told us.
#[derive(Debug, Default)]
pub(crate) struct ReceiveData {
    pub(crate) stdout: Vec<String>,
    pub(crate) stderr: Vec<String>,
    /// `<rsp:ExitCode>` from the terminal CommandState, if present.
    pub(crate) exit_code: Option<i32>,
    /// PSRP PIPELINE_STATE value, if a state message completed.
    pub(crate) pipeline_state: Option<i32>,
    /// PSRP RUNSPACEPOOL_STATE value.
    pub(crate) runspace_state: Option<i32>,
    /// Terminal WSMan CommandState (`.../Done`) seen.
    pub(crate) command_done: bool,
    /// RUNSPACEPOOL_INIT_DATA seen (INIT_RUNSPACEPOOL acknowledged).
    pub(crate) pool_initialized: bool,
    /// Server-advertised PSRP protocol version from SESSION_CAPABILITY.
    pub(crate) protocol_version: Option<String>,
    /// Reassembled, not-yet-attributed protocol error text (pipeline failure).
    pub(crate) failure: Option<String>,
}

impl ReceiveData {
    pub(crate) fn is_terminal(&self) -> bool {
        self.command_done
            || matches!(
                self.pipeline_state,
                Some(PIPELINE_STOPPED | PIPELINE_COMPLETED | PIPELINE_FAILED)
            )
    }
}

fn attr_value(element: &BytesStart, wanted: &str) -> Option<String> {
    element
        .attributes()
        .filter_map(|attr| attr.ok())
        .find(|attr| attr.key.local_name().as_ref() == wanted.as_bytes())
        .map(|attr| String::from_utf8_lossy(attr.value.as_ref()).into_owned())
}

/// Parse a WSMan Receive response body. All PSRP messages are checked
/// against `expected_rpid`; pipeline output is additionally checked against
/// `expected_pid` (messages for other pipelines in the same runspace pool,
/// e.g. a racing Signal response, must not leak into this command's output).
pub(crate) fn parse_receive(
    xml: &str,
    defragmenter: &mut Defragmenter,
    expected_rpid: Uuid,
    expected_pid: Option<Uuid>,
) -> Result<ReceiveData> {
    if xml.len() > MAX_XML_BYTES {
        return Err(protocol_error("WSMan response exceeds 16 MiB XML limit"));
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut data = ReceiveData::default();
    let mut depth = 0usize;
    let mut nodes = 0usize;
    let mut in_stream = false;
    let mut stream_name = String::new();
    let mut stream_text = String::new();
    let mut in_command_state = false;
    let mut in_exit_code = false;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(protocol_error("WSMan response exceeds XML depth limit"));
                }
                nodes += 1;
                if nodes > MAX_XML_NODES {
                    return Err(protocol_error("WSMan response exceeds XML node limit"));
                }
                match element.local_name().as_ref() {
                    b"Stream" => {
                        // Stream-level pipeline filter: ignore output
                        // belonging to a different pipeline.
                        let foreign = match (expected_pid, attr_value(&element, "CommandId")) {
                            (Some(expected), Some(command)) => {
                                Uuid::parse_str(&command).is_ok_and(|id| id != expected)
                            }
                            _ => false,
                        };
                        in_stream = !foreign;
                        stream_name = attr_value(&element, "Name").unwrap_or_default();
                        stream_text.clear();
                    }
                    b"CommandState" => {
                        in_command_state = true;
                        if let Some(state) = attr_value(&element, "State") {
                            if state.ends_with("/CommandState/Done") {
                                data.command_done = true;
                            }
                        }
                    }
                    b"ExitCode" if in_command_state => in_exit_code = true,
                    _ => {}
                }
            }
            Ok(quick_xml::events::Event::Text(text)) => {
                if in_stream {
                    if let Ok(raw) = text.decode() {
                        stream_text.push_str(&raw);
                    }
                } else if in_exit_code {
                    if let Ok(raw) = text.decode() {
                        data.exit_code = raw.trim().parse().ok();
                    }
                }
            }
            Ok(quick_xml::events::Event::End(element)) => {
                match element.local_name().as_ref() {
                    b"Stream" => {
                        if in_stream && !stream_text.trim().is_empty() {
                            handle_stream_chunk(&stream_text, &stream_name, defragmenter, expected_rpid, expected_pid, &mut data)?;
                        }
                        in_stream = false;
                        stream_name.clear();
                        stream_text.clear();
                    }
                    b"CommandState" => in_command_state = false,
                    b"ExitCode" => in_exit_code = false,
                    _ => {}
                }
                depth = depth.saturating_sub(1);
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(error) => {
                return Err(protocol_error(format!("invalid WSMan response XML: {error}")));
            }
            _ => {}
        }
    }
    Ok(data)
}

fn handle_stream_chunk(
    chunk: &str,
    stream_name: &str,
    defragmenter: &mut Defragmenter,
    expected_rpid: Uuid,
    expected_pid: Option<Uuid>,
    data: &mut ReceiveData,
) -> Result<()> {
    for message in decode_base64_stream(chunk)? {
        defragmenter.push_message(&message)?;
        // Drain after every message: one Stream chunk can carry several
        // concatenated messages, each a complete object of its own.
        while let Some(complete) = defragmenter.take_complete()? {
            handle_psrp_message(&complete, stream_name, expected_rpid, expected_pid, data)?;
        }
    }
    Ok(())
}

fn handle_psrp_message(
    message: &[u8],
    stream_name: &str,
    expected_rpid: Uuid,
    expected_pid: Option<Uuid>,
    data: &mut ReceiveData,
) -> Result<()> {
    if message.len() < PSRP_HEADER_LEN {
        return Err(protocol_error("reassembled PSRP message shorter than 40-byte header"));
    }
    let message_type = u32::from_le_bytes(message[4..8].try_into().expect("4 bytes"));
    let rpid = Uuid::from_bytes_le(message[8..24].try_into().expect("16 bytes"));
    let pid = Uuid::from_bytes_le(message[24..40].try_into().expect("16 bytes"));
    if rpid != expected_rpid {
        // Not our runspace pool: drop, do not attribute to this command.
        return Ok(());
    }
    let mut payload = &message[PSRP_HEADER_LEN..];
    if payload.starts_with(&[0xEF, 0xBB, 0xBF]) {
        payload = &payload[3..];
    }
    let payload = std::str::from_utf8(payload)
        .map_err(|_| protocol_error("PSRP payload is not valid UTF-8"))?;
    match message_type {
        MT_PIPELINE_OUTPUT => {
            if expected_pid.is_some_and(|expected| pid != expected) {
                return Ok(());
            }
            let values = extract_output_text(payload);
            match stream_name {
                "stderr" => data.stderr.extend(values),
                _ => data.stdout.extend(values),
            }
        }
        MT_ERROR_RECORD => {
            if expected_pid.is_some_and(|expected| pid != expected) {
                return Ok(());
            }
            let text = extract_error_text(payload);
            if !text.is_empty() {
                data.stderr.push(text);
            }
        }
        MT_PIPELINE_STATE => {
            if let Some(state) = extract_i32(payload, "PipelineState") {
                data.pipeline_state = Some(state);
                if state == PIPELINE_FAILED {
                    data.failure = Some("PowerShell pipeline failed".to_string());
                }
            }
        }
        MT_RUNSPACEPOOL_STATE => {
            if let Some(state) = extract_i32(payload, "RunspaceState") {
                data.runspace_state = Some(state);
                if state == RUNSPACE_BROKEN {
                    return Err(protocol_error("WinRM runspace pool entered the Broken state"));
                }
            }
        }
        MT_RUNSPACEPOOL_INIT_DATA | MT_APPLICATION_PRIVATE_DATA => {
            data.pool_initialized = true;
        }
        MT_SESSION_CAPABILITY => {
            if data.protocol_version.is_none() {
                data.protocol_version = extract_named_string(payload, "protocolversion");
            }
        }
        _ => {}
    }
    Ok(())
}

/// Extract the fault reason from a WSMan SOAP fault, if this is a fault body.
pub(crate) fn parse_fault(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut in_reason = false;
    let mut in_value = false;
    let mut reason = String::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => match element.local_name().as_ref() {
                b"Reason" => in_reason = true,
                b"Text" if in_reason => in_value = true,
                b"Value" if !in_reason => in_value = true,
                _ => {}
            },
            Ok(quick_xml::events::Event::Text(text)) => {
                if in_value {
                    if let Ok(raw) = text.decode() {
                        if !reason.is_empty() {
                            reason.push_str(": ");
                        }
                        reason.push_str(&xml_unescape(&raw));
                    }
                }
            }
            Ok(quick_xml::events::Event::End(element)) => match element.local_name().as_ref() {
                b"Reason" => in_reason = false,
                b"Text" | b"Value" => in_value = false,
                _ => {}
            },
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }
    if reason.is_empty() {
        None
    } else {
        Some(reason)
    }
}

// ---------------------------------------------------------------------------
// WSMan SOAP envelopes
// ---------------------------------------------------------------------------

pub(crate) const NS_SOAP: &str = "http://www.w3.org/2003/05/soap-envelope";
pub(crate) const NS_WSA: &str = "http://schemas.xmlsoap.org/ws/2004/08/addressing";
pub(crate) const NS_WSMAN: &str = "http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd";
pub(crate) const NS_WSMV: &str = "http://schemas.microsoft.com/wbem/wsman/1/wsman.xsd";
pub(crate) const NS_RSP: &str = "http://schemas.microsoft.com/wbem/wsman/1/windows/shell";

pub(crate) const ACTION_CREATE: &str = "http://schemas.xmlsoap.org/ws/2004/09/transfer/Create";
pub(crate) const ACTION_DELETE: &str = "http://schemas.xmlsoap.org/ws/2004/09/transfer/Delete";
pub(crate) const ACTION_COMMAND: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Command";
pub(crate) const ACTION_RECEIVE: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Receive";
pub(crate) const ACTION_SIGNAL: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Signal";
pub(crate) const ACTION_SEND: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Send";
pub(crate) const RESOURCE_SHELL: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/cmd";
pub(crate) const SIGNAL_TERMINATE: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/signal/terminate";

fn envelope_header(action: &str, to: &str, session_id: Option<Uuid>) -> String {
    let message_id = Uuid::new_v4();
    let mut header = format!(
        "<s:Header>\
           <wsa:To>{to}</wsa:To>\
           <wsa:ReplyTo><wsa:Address s:mustUnderstand=\"true\">http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</wsa:Address></wsa:ReplyTo>\
           <wsa:MessageID>urn:uuid:{message_id}</wsa:MessageID>\
           <wsa:Action s:mustUnderstand=\"true\">{action}</wsa:Action>\
           <wsman:ResourceURI s:mustUnderstand=\"true\">{RESOURCE_SHELL}</wsman:ResourceURI>"
    );
    if let Some(session_id) = session_id {
        header.push_str(&format!(
            "<wsmv:SessionId s:mustUnderstand=\"false\">urn:uuid:{session_id}</wsmv:SessionId>"
        ));
    }
    header.push_str("</s:Header>");
    header
}

fn selector_set(shell_id: &str) -> String {
    format!(
        "<wsman:SelectorSet><wsman:Selector Name=\"ShellId\">{shell_id}</wsman:Selector></wsman:SelectorSet>"
    )
}

fn wrap_envelope(header: String, body: String) -> String {
    format!(
        "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:wsa=\"{NS_WSA}\" xmlns:wsman=\"{NS_WSMAN}\" \
         xmlns:wsmv=\"{NS_WSMV}\" xmlns:rsp=\"{NS_RSP}\">{header}<s:Body>{body}</s:Body></s:Envelope>"
    )
}

/// WSMan Create: open a persistent shell. Returns the envelope.
pub(crate) fn create_shell_envelope(url: &str, session_id: Uuid) -> String {
    let body = "<rsp:Shell><rsp:InputStreams>stdin</rsp:InputStreams>\
                <rsp:OutputStreams>stdout stderr</rsp:OutputStreams></rsp:Shell>";
    wrap_envelope(envelope_header(ACTION_CREATE, url, Some(session_id)), body.to_string())
}

/// WSMan Delete: close the persistent shell.
pub(crate) fn delete_shell_envelope(url: &str, shell_id: &str, session_id: Uuid) -> String {
    let mut header = envelope_header(ACTION_DELETE, url, Some(session_id));
    header.push_str(&selector_set(shell_id));
    wrap_envelope(header, String::new())
}

/// WSMan Command: start a pipeline in the shell. Returns the envelope.
pub(crate) fn command_envelope(url: &str, shell_id: &str, command: &str, session_id: Uuid) -> String {
    let mut header = envelope_header(ACTION_COMMAND, url, Some(session_id));
    header.push_str(&selector_set(shell_id));
    let body = format!(
        "<rsp:CommandLine><rsp:Command>{}</rsp:Command></rsp:CommandLine>",
        xml_escape(command)
    );
    wrap_envelope(header, body)
}

/// WSMan Receive: poll the given pipeline's stdout/stderr streams.
pub(crate) fn receive_envelope(url: &str, shell_id: &str, pid: Uuid, session_id: Uuid) -> String {
    let mut header = envelope_header(ACTION_RECEIVE, url, Some(session_id));
    header.push_str(&selector_set(shell_id));
    let body = format!(
        "<rsp:Receive><rsp:DesiredStream CommandId=\"{pid}\">stdout stderr</rsp:DesiredStream></rsp:Receive>"
    );
    wrap_envelope(header, body)
}

/// WSMan Signal: terminate the given pipeline.
pub(crate) fn signal_envelope(url: &str, shell_id: &str, pid: Uuid, session_id: Uuid) -> String {
    let mut header = envelope_header(ACTION_SIGNAL, url, Some(session_id));
    header.push_str(&selector_set(shell_id));
    let body = format!(
        "<rsp:Signal CommandId=\"{pid}\"><rsp:Code>{SIGNAL_TERMINATE}</rsp:Code></rsp:Signal>"
    );
    wrap_envelope(header, body)
}

/// WSMan Send: write one chunk of PSRP bytes into the pool command's stdin
/// stream. PSRP client → server traffic rides the shell's stdin stream of
/// the runspace-pool command ([MS-PSRP] 3.1.4.1).
pub(crate) fn send_envelope(url: &str, shell_id: &str, pid: Uuid, base64_payload: &str, session_id: Uuid) -> String {
    let mut header = envelope_header(ACTION_SEND, url, Some(session_id));
    header.push_str(&selector_set(shell_id));
    let body = format!(
        "<rsp:Send><rsp:Stream Name=\"stdin\" CommandId=\"{pid}\">{base64_payload}</rsp:Stream></rsp:Send>"
    );
    wrap_envelope(header, body)
}

/// Parse the ShellId out of a Create response.
pub(crate) fn parse_create_response(xml: &str) -> Result<String> {
    find_element_attribute(xml, b"Shell", "ShellId")
        .ok_or_else(|| protocol_error("Create response carries no rsp:Shell ShellId"))
}

/// Parse the pipeline (Command) id out of a Command response.
pub(crate) fn parse_command_response(xml: &str) -> Result<Uuid> {
    let id = find_element_attribute(xml, b"CommandResponse", "CommandId")
        .ok_or_else(|| protocol_error("Command response carries no rsp:CommandResponse CommandId"))?;
    Uuid::parse_str(&id).map_err(|_| protocol_error("Command response CommandId is not a UUID"))
}

fn find_element_attribute(xml: &str, element: &[u8], attribute: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(start)) => {
                if start.local_name().as_ref() == element {
                    return attr_value(&start, attribute);
                }
            }
            Ok(quick_xml::events::Event::Empty(start)) => {
                if start.local_name().as_ref() == element {
                    return attr_value(&start, attribute);
                }
            }
            Ok(quick_xml::events::Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// PSRP CLIXML payloads
// ---------------------------------------------------------------------------

/// CLIXML payload for SESSION_CAPABILITY: advertise protocol 2.3.
pub(crate) fn session_capability_payload() -> Vec<u8> {
    b"<Obj RefId=\"0\"><MS>\
        <S N=\"protocolversion\">2.3</S>\
        <S N=\"PSVersion\">5.1.1</S>\
        <S N=\"SerializationVersion\">1.1.0.1</S>\
       </MS></Obj>"
        .to_vec()
}

/// CLIXML payload for INIT_RUNSPACEPOOL: exactly one runspace, null host.
pub(crate) fn init_runspace_pool_payload() -> Vec<u8> {
    b"<Obj RefId=\"0\"><MS>\
        <I32 N=\"MinRunspaces\">1</I32>\
        <I32 N=\"MaxRunspaces\">1</I32>\
        <Obj N=\"PSThreadOptions\" RefId=\"1\"><TN RefId=\"0\">\
          <T>System.Management.Automation.PSThreadOptions</T><T>System.Enum</T>\
          <T>System.ValueType</T><T>System.Object</T></TN>\
          <ToString>Default</ToString><I32>0</I32></Obj>\
        <Obj N=\"ApartmentState\" RefId=\"2\"><TN RefId=\"1\">\
          <T>System.Management.Automation.ApartmentState</T><T>System.Enum</T>\
          <T>System.ValueType</T><T>System.Object</T></TN>\
          <ToString>Unknown</ToString><I32>0</I32></Obj>\
        <Obj N=\"HostInfo\" RefId=\"3\"><MS>\
          <B N=\"_isHostNull\">true</B><B N=\"_isHostUINull\">true</B>\
          <B N=\"_isHostRawUINull\">true</B><B N=\"_useRunspaceHost\">true</B>\
        </MS></Obj>\
       </MS></Obj>"
        .to_vec()
}

fn pipeline_result_types_none(ref_id: usize, tn_ref: usize) -> String {
    format!(
        "<Obj N=\"{{name}}\" RefId=\"{ref_id}\"><TN RefId=\"{tn_ref}\">\
           <T>System.Management.Automation.Runspaces.PipelineResultTypes</T><T>System.Enum</T>\
           <T>System.ValueType</T><T>System.Object</T></TN>\
         <ToString>None</ToString><I32>0</I32></Obj>"
    )
}

/// CLIXML payload for CREATE_PIPELINE. `protocol_version` is the negotiated
/// (min of both sides) PSRP version: MergeInformation requires 2.3.
pub(crate) fn create_pipeline_payload(command: &str, protocol_version: &str) -> Vec<u8> {
    let command = xml_escape(command);
    let merge_info = if protocol_version.starts_with("2.3") {
        pipeline_result_types_none(10, 2).replace("{name}", "MergeInformation")
    } else {
        String::new()
    };
    format!(
        "<Obj RefId=\"0\"><MS>\
           <B N=\"NoInput\">true</B>\
           <Obj N=\"ApartmentState\" RefId=\"1\"><TN RefId=\"0\">\
             <T>System.Management.Automation.ApartmentState</T><T>System.Enum</T>\
             <T>System.ValueType</T><T>System.Object</T></TN>\
             <ToString>Unknown</ToString><I32>0</I32></Obj>\
           <Obj N=\"RemoteStreamOptions\" RefId=\"2\"><TN RefId=\"1\">\
             <T>System.Management.Automation.RemoteStreamOptions</T><T>System.Enum</T>\
             <T>System.ValueType</T><T>System.Object</T></TN>\
             <ToString>None</ToString><I32>0</I32></Obj>\
           <B N=\"AddToHistory\">false</B>\
           <Obj N=\"HostInfo\" RefId=\"3\"><MS>\
             <B N=\"_isHostNull\">true</B><B N=\"_isHostUINull\">true</B>\
             <B N=\"_isHostRawUINull\">true</B><B N=\"_useRunspaceHost\">true</B>\
           </MS></Obj>\
           <Obj N=\"PowerShell\" RefId=\"4\"><MS>\
             <B N=\"IsNested\">false</B>\
             <Obj N=\"Commands\" RefId=\"5\"><TN RefId=\"2\">\
               <T>System.Collections.Generic.List`1[[System.Management.Automation.PSObject, System.Management.Automation, Version=1.0.0.0, Culture=neutral, PublicKeyToken=31bf3856ad364e35]]</T>\
               <T>System.Object</T></TN>\
               <LST><Obj RefId=\"6\"><MS>\
                 <S N=\"Cmd\">{command}</S>\
                 <B N=\"IsScript\">true</B>\
                 <B N=\"UseLocalScope\">false</B>\
                 {merge_my_result}\
                 {merge_to_result}\
                 {merge_previous}\
                 {merge_error}\
                 {merge_warning}\
                 {merge_verbose}\
                 {merge_debug}\
                 {merge_info}\
                 <Nil N=\"Args\" />\
               </MS></Obj></LST></Obj>\
           </MS></Obj>\
           <B N=\"IsNested\">false</B>\
         </MS></Obj>",
        command = command,
        merge_my_result = pipeline_result_types_none(7, 3).replace("{name}", "MergeMyResult"),
        merge_to_result = pipeline_result_types_none(8, 3).replace("{name}", "MergeToResult"),
        merge_previous = pipeline_result_types_none(9, 3).replace("{name}", "MergePreviousResults"),
        merge_error = pipeline_result_types_none(11, 3).replace("{name}", "MergeError"),
        merge_warning = pipeline_result_types_none(12, 3).replace("{name}", "MergeWarning"),
        merge_verbose = pipeline_result_types_none(13, 3).replace("{name}", "MergeVerbose"),
        merge_debug = pipeline_result_types_none(14, 3).replace("{name}", "MergeDebug"),
        merge_info = merge_info,
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn base64(data: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(data)
    }

    /// Wrap a PSRP message the way a server would put it on the wire:
    /// message header + fragment header + payload, base64-encoded.
    fn server_message(message_type: u32, rpid: Uuid, pid: Uuid, payload: &[u8]) -> Vec<u8> {
        // Server messages use destination CLIENT (1).
        let mut out = Vec::new();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&message_type.to_le_bytes());
        out.extend_from_slice(&rpid.to_bytes_le());
        out.extend_from_slice(&pid.to_bytes_le());
        out.extend_from_slice(&psrp_single_fragment(0, payload));
        out
    }

    #[test]
    fn defrag_reassembles_fragmented_message() {
        let rpid = Uuid::new_v4();
        let message = b"fragmented-output-payload";
        let first = &message[..10];
        let second = &message[10..];
        let mut frag1 = Vec::new();
        frag1.extend_from_slice(&7u64.to_be_bytes());
        frag1.extend_from_slice(&0u64.to_be_bytes());
        frag1.extend_from_slice(&(first.len() as u32).to_be_bytes());
        frag1.push(FRAGMENT_FLAG_START);
        frag1.extend_from_slice(first);
        let mut frag2 = Vec::new();
        frag2.extend_from_slice(&7u64.to_be_bytes());
        frag2.extend_from_slice(&1u64.to_be_bytes());
        frag2.extend_from_slice(&(second.len() as u32).to_be_bytes());
        frag2.push(FRAGMENT_FLAG_END);
        frag2.extend_from_slice(second);
        let msg1 = {
            let mut m = Vec::new();
            m.extend_from_slice(&DEST_SERVER.to_le_bytes());
            m.extend_from_slice(&MT_PIPELINE_OUTPUT.to_le_bytes());
            m.extend_from_slice(&rpid.to_bytes_le());
            m.extend_from_slice(&Uuid::nil().to_bytes_le());
            m.extend_from_slice(&frag1);
            m
        };
        let msg2 = {
            let mut m = Vec::new();
            m.extend_from_slice(&DEST_SERVER.to_le_bytes());
            m.extend_from_slice(&MT_PIPELINE_OUTPUT.to_le_bytes());
            m.extend_from_slice(&rpid.to_bytes_le());
            m.extend_from_slice(&Uuid::nil().to_bytes_le());
            m.extend_from_slice(&frag2);
            m
        };
        let mut defrag = Defragmenter::new();
        defrag.push_message(&msg2).unwrap();
        assert!(defrag.take_complete().unwrap().is_none());
        defrag.push_message(&msg1).unwrap();
        let complete = defrag.take_complete().unwrap().expect("reassembled");
        assert_eq!(&complete[40..], message);
    }

    #[test]
    fn defrag_rejects_duplicate_fragment() {
        let rpid = Uuid::new_v4();
        let message = server_message(MT_PIPELINE_OUTPUT, rpid, Uuid::nil(), b"x");
        let mut defrag = Defragmenter::new();
        defrag.push_message(&message).unwrap();
        let err = defrag.push_message(&message).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
    }

    #[test]
    fn defrag_rejects_truncated_message() {
        let rpid = Uuid::new_v4();
        let payload = b"hello";
        let mut frag0 = Vec::new();
        frag0.extend_from_slice(&9u64.to_be_bytes());
        frag0.extend_from_slice(&0u64.to_be_bytes());
        frag0.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frag0.push(FRAGMENT_FLAG_START);
        frag0.extend_from_slice(payload);
        let mut msg = psrp_message(MT_PIPELINE_OUTPUT, rpid, Uuid::nil(), &[]);
        msg.extend_from_slice(&frag0);
        let mut end = Vec::new();
        end.extend_from_slice(&9u64.to_be_bytes());
        end.extend_from_slice(&2u64.to_be_bytes());
        end.extend_from_slice(&1u32.to_be_bytes());
        end.push(FRAGMENT_FLAG_END);
        end.push(b'!');
        let mut msg2 = psrp_message(MT_PIPELINE_OUTPUT, rpid, Uuid::nil(), &[]);
        msg2.extend_from_slice(&end);
        let mut defrag = Defragmenter::new();
        defrag.push_message(&msg).unwrap();
        defrag.push_message(&msg2).unwrap();
        let err = defrag.take_complete().unwrap_err();
        assert!(err.to_string().contains("truncated"), "{err}");
    }

    #[test]
    fn parses_receive_output_error_and_exit() {
        let rpid = Uuid::new_v4();
        let pid = Uuid::new_v4();
        let output = server_message(
            MT_PIPELINE_OUTPUT,
            rpid,
            pid,
            b"<S>hello</S><S>world</S>",
        );
        let error = server_message(
            MT_ERROR_RECORD,
            rpid,
            pid,
            b"<Obj RefId=\"0\"><MS><Obj N=\"Exception\" RefId=\"1\"><MS>\
              <S N=\"Message\">boom</S></MS></Obj></MS></Obj>",
        );
        let xml = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:ReceiveResponse>\
                 <rsp:Stream Name=\"stdout\" CommandId=\"{pid}\">{}</rsp:Stream>\
                 <rsp:Stream Name=\"stderr\" CommandId=\"{pid}\">{}</rsp:Stream>\
                 <rsp:CommandState State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done\">\
                   <rsp:ExitCode>7</rsp:ExitCode>\
                 </rsp:CommandState>\
               </rsp:ReceiveResponse>\
             </s:Body></s:Envelope>",
            base64(&output),
            base64(&error),
        );
        let mut defrag = Defragmenter::new();
        let data = parse_receive(&xml, &mut defrag, rpid, Some(pid)).unwrap();
        assert_eq!(data.stdout, vec!["hello".to_string(), "world".to_string()]);
        assert_eq!(data.stderr, vec!["boom".to_string()]);
        assert_eq!(data.exit_code, Some(7));
        assert!(data.is_terminal());
    }

    #[test]
    fn command_state_must_match_expected_pipeline() {
        let rpid = Uuid::new_v4();
        let mine = Uuid::new_v4();
        let other = Uuid::new_v4();
        let foreign = server_message(MT_PIPELINE_OUTPUT, rpid, other, b"<S>foreign</S>");
        let xml = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:ReceiveResponse>\
                 <rsp:Stream Name=\"stdout\" CommandId=\"{other}\">{}</rsp:Stream>\
                 <rsp:Stream Name=\"stdout\" CommandId=\"{mine}\">{}</rsp:Stream>\
               </rsp:ReceiveResponse>\
             </s:Body></s:Envelope>",
            base64(&foreign),
            base64(&server_message(
                MT_PIPELINE_OUTPUT,
                rpid,
                mine,
                b"<S>mine</S>"
            )),
        );
        let mut defrag = Defragmenter::new();
        let data = parse_receive(&xml, &mut defrag, rpid, Some(mine)).unwrap();
        assert_eq!(data.stdout, vec!["mine".to_string()]);
    }

    #[test]
    fn decodes_clixml_surrogate_pairs_and_escaped_marker() {
        let decoded = decode_ps_string("icon: _xD83D__xDE00_ and _x0060_tick_x0060_");
        assert_eq!(decoded, "icon: \u{1F600} and `tick`");
    }

    #[test]
    fn decodes_concatenated_base64_in_one_stream() {
        let rpid = Uuid::new_v4();
        let first = server_message(MT_PIPELINE_OUTPUT, rpid, Uuid::nil(), b"<S>a</S>");
        let second = server_message(MT_PIPELINE_OUTPUT, rpid, Uuid::nil(), b"<S>b</S>");
        let mut joined = base64(&first);
        joined.push_str(&base64(&second));
        let xml = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:ReceiveResponse><rsp:Stream Name=\"stdout\">{joined}</rsp:Stream></rsp:ReceiveResponse>\
             </s:Body></s:Envelope>"
        );
        let mut defrag = Defragmenter::new();
        let data = parse_receive(&xml, &mut defrag, rpid, None).unwrap();
        assert_eq!(data.stdout, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn parses_create_and_command_responses() {
        let shell_id = Uuid::new_v4();
        let pid = Uuid::new_v4();
        let create = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:Shell ShellId=\"{shell_id}\"><rsp:ResourceUri>whatever</rsp:ResourceUri></rsp:Shell>\
             </s:Body></s:Envelope>"
        );
        assert_eq!(parse_create_response(&create).unwrap(), shell_id.to_string());
        let command = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:CommandResponse CommandId=\"{pid}\"/>\
             </s:Body></s:Envelope>"
        );
        assert_eq!(parse_command_response(&command).unwrap(), pid);
    }
}
