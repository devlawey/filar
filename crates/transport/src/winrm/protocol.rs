//! WSMan/PSRP wire codec for the WinRM executor (#708).
//!
//! This module is pure parsing/encoding: no I/O, no authentication. It
//! understands enough of [MS-WSMV] and [MS-PSRP] to drive one persistent
//! runspace pool over one persistent shell, following the wire formats of
//! the reference pypsrp implementation:
//!
//! - WSMan SOAP envelopes for Create (carrying the PSRP `creationXml`),
//!   CommandLine (pipeline start), Send, Receive, Signal, Delete — all
//!   addressed to the PowerShell resource URI.
//! - PSRP message framing (40-byte header, [MS-PSRP] 2.2.1) and fragment
//!   packing/reassembly (21-byte fragment header, [MS-PSRP] 2.2.2.1) with
//!   strict in-order / duplicate / truncation checks.
//! - CLIXML text decoding (`_xHHHH_` escapes, including surrogate pairs).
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
/// Pending (started, not yet ended) objects per Defragmenter, and their
/// total buffered bytes across Receive calls.
const MAX_PSRP_OBJECTS: usize = 256;
const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

// PSRP message types ([MS-PSRP] 2.2.1) used by this executor.
pub(crate) const MT_SESSION_CAPABILITY: u32 = 0x0001_0002;
pub(crate) const MT_INIT_RUNSPACEPOOL: u32 = 0x0001_0004;
pub(crate) const MT_CREATE_PIPELINE: u32 = 0x0002_1006;
pub(crate) const MT_RUNSPACEPOOL_STATE: u32 = 0x0002_1005;
pub(crate) const MT_RUNSPACEPOOL_INIT_DATA: u32 = 0x0002_100B;
pub(crate) const MT_APPLICATION_PRIVATE_DATA: u32 = 0x0002_1009;
pub(crate) const MT_PIPELINE_OUTPUT: u32 = 0x0004_1004;
pub(crate) const MT_ERROR_RECORD: u32 = 0x0004_1005;
pub(crate) const MT_PIPELINE_STATE: u32 = 0x0004_1006;

/// PSRP destination: server (client → server messages).
pub(crate) const DEST_SERVER: u32 = 2;

/// WSMan fault `2150858793` (0x80338129): the Receive operation timed out
/// server-side. Not fatal — the command may still be running; the client
/// polls again while its own command budget lasts.
pub(crate) const WINRM_RECEIVE_TIMEOUT_FAULT: u32 = 2_150_858_793;

// RunspacePool / pipeline states ([MS-PSRP] 2.2.2.9 / 2.2.2.21).
pub(crate) const RUNSPACE_OPENED: i32 = 2;
pub(crate) const RUNSPACE_BROKEN: i32 = 5;
pub(crate) const PIPELINE_STOPPED: i32 = 3;
pub(crate) const PIPELINE_COMPLETED: i32 = 4;
pub(crate) const PIPELINE_FAILED: i32 = 5;

/// Length of the PSRP message header ([MS-PSRP] 2.2.1).
const PSRP_HEADER_LEN: usize = 40;
/// Length of the PSRP fragment header ([MS-PSRP] 2.2.2.1): object id u64 BE,
/// fragment id u64 BE, start/end flags u8, data length u32 BE.
const FRAGMENT_HEADER_LEN: usize = 21;

/// Maximum data bytes carried by one outgoing fragment. Deliberately
/// conservative: well under the default 150 KiB WSMan envelope even after
/// base64 expansion, so no MaxEnvelopeSize negotiation is required.
const FRAGMENT_DATA_MAX: usize = 32 * 1024;

pub(crate) const FRAGMENT_FLAG_START: u8 = 0x01;
pub(crate) const FRAGMENT_FLAG_END: u8 = 0x02;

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

/// Pack one fragment ([MS-PSRP] 2.2.2.1, pypsrp `Fragment.pack`): object id
/// u64 BE, fragment id u64 BE, start/end flags u8, data length u32 BE, then
/// the data. The data is a slice of the *complete* packed PSRP message, so
/// fragment 0 always begins with the 40-byte PSRP message header.
fn pack_fragment(object_id: u64, fragment_id: u64, data: &[u8], start: bool, end: bool) -> Vec<u8> {
    let mut flags = 0u8;
    if start {
        flags |= FRAGMENT_FLAG_START;
    }
    if end {
        flags |= FRAGMENT_FLAG_END;
    }
    let mut out = Vec::with_capacity(FRAGMENT_HEADER_LEN + data.len());
    out.extend_from_slice(&object_id.to_be_bytes());
    out.extend_from_slice(&fragment_id.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// Fragment one packed PSRP message (pypsrp `Fragmenter.fragment`): the
/// message is sliced into data chunks of at most [`FRAGMENT_DATA_MAX`] bytes
/// and each chunk is wrapped in its own fragment.
pub(crate) fn fragment_message(object_id: u64, message: &[u8]) -> Vec<Vec<u8>> {
    let mut fragments = Vec::new();
    let mut fragment_id = 0u64;
    let mut start = true;
    let mut offset = 0usize;
    while offset < message.len() || (message.is_empty() && fragment_id == 0) {
        let end = (offset + FRAGMENT_DATA_MAX).min(message.len());
        let last = end >= message.len();
        fragments.push(pack_fragment(object_id, fragment_id, &message[offset..end], start, last));
        fragment_id += 1;
        start = false;
        offset = end;
        if message.is_empty() {
            break;
        }
    }
    fragments
}

/// Pack several packed PSRP messages into one fragment stream (pypsrp
/// `Fragmenter.fragment_multiple`): messages share fragment capacity, so the
/// tail of one fragment can carry the beginning of the next message. The
/// SESSION_CAPABILITY + INIT_RUNSPACEPOOL pair sent at pool open travels
/// exactly this way inside the Create `creationXml`. Each message gets its
/// own object id from `messages[i].0` — pypsrp allocates a fresh
/// `outgoing_counter` value per block (`Fragmenter.fragment` increments it
/// on every call), and [MS-PSRP] 2.2.2.1 numbers fragments per message
/// starting at 0, so ids legitimately repeat across messages.
pub(crate) fn fragment_messages(messages: &[(u64, Vec<u8>)]) -> Vec<Vec<u8>> {
    let mut fragments: Vec<Vec<u8>> = Vec::new();
    let mut remaining = FRAGMENT_DATA_MAX;
    for (object_id, message) in messages {
        let mut offset = 0usize;
        let mut fragment_id = 0u64;
        let mut start = true;
        // First chunk fits into the previous fragment's leftover capacity.
        if offset < message.len() && remaining < FRAGMENT_DATA_MAX && remaining > 0 {
            let take = remaining.min(message.len());
            let last = take >= message.len();
            fragments.push(pack_fragment(*object_id, fragment_id, &message[..take], true, last));
            fragment_id += 1;
            start = false;
            offset = take;
        }
        while offset < message.len() {
            let end = (offset + FRAGMENT_DATA_MAX).min(message.len());
            let last = end >= message.len();
            fragments.push(pack_fragment(*object_id, fragment_id, &message[offset..end], start, last));
            fragment_id += 1;
            start = false;
            offset = end;
        }
        // pypsrp appends the packed first fragment of the next block to the
        // packed bytes of the previous one; the caller concatenates all
        // packed fragments, producing the identical byte stream. Leftover
        // capacity is re-read from the last fragment's data length.
        remaining = FRAGMENT_DATA_MAX
            - fragments
                .last()
                .map(|packed| {
                    let len = u32::from_be_bytes(packed[17..21].try_into().expect("4 bytes")) as usize;
                    len.min(FRAGMENT_DATA_MAX)
                })
                .unwrap_or(0);
    }
    fragments
}

/// Wrap a PSRP message in a single start+end fragment. Test helper that
/// mirrors what a server puts on the wire inside one `Stream` element.
#[cfg(test)]
pub(crate) fn psrp_single_fragment(object_id: u64, message: &[u8]) -> Vec<u8> {
    pack_fragment(object_id, 0, message, true, true)
}

/// Partially reassembled message for one PSRP object id (pypsrp
/// `Fragmenter.incoming_buffer`).
struct ObjectBuffer {
    data: Vec<u8>,
    /// Next expected fragment id for this object.
    next_id: u64,
    fragments: usize,
}

/// Reassembles fragmented PSRP messages from decoded WSMan `Stream` bytes.
///
/// A `Stream` element carries base64 of one or more packed fragments;
/// several fragments (possibly for several messages) can share one element.
/// Reassembly follows pypsrp's `Fragmenter.defragment`: fragments must arrive
/// in id order per object, a `start` flag begins a new message for the
/// object, and the matching `end` flag completes it. Duplicates, gaps, or
/// excessive sizes are protocol errors rather than silent corruption.
pub(crate) struct Defragmenter {
    buffers: std::collections::BTreeMap<u64, ObjectBuffer>,
}

impl Defragmenter {
    pub(crate) fn new() -> Self {
        Self {
            buffers: std::collections::BTreeMap::new(),
        }
    }

    /// Feed one packed fragment (21-byte header + data). Returns the complete
    /// reassembled PSRP message when this fragment ended one.
    pub(crate) fn push(&mut self, fragment: &[u8]) -> Result<Option<Vec<u8>>> {
        if fragment.len() < FRAGMENT_HEADER_LEN {
            return Err(protocol_error(format!(
                "PSRP fragment of {} bytes is shorter than the {}-byte fragment header",
                fragment.len(),
                FRAGMENT_HEADER_LEN
            )));
        }
        let object_id = u64::from_be_bytes(fragment[0..8].try_into().expect("8 bytes"));
        let fragment_id = u64::from_be_bytes(fragment[8..16].try_into().expect("8 bytes"));
        let flags = fragment[16];
        let length = u32::from_be_bytes(fragment[17..21].try_into().expect("4 bytes")) as usize;
        let data = &fragment[FRAGMENT_HEADER_LEN..];
        if data.len() != length {
            return Err(protocol_error(format!(
                "PSRP fragment {fragment_id} declares {length} bytes but carries {}",
                data.len()
            )));
        }

        let start = flags & FRAGMENT_FLAG_START != 0;
        let end = flags & FRAGMENT_FLAG_END != 0;
        let fresh = !self.buffers.contains_key(&object_id);
        if !fresh && start {
            // A start flag for an object that is still being reassembled
            // would silently discard the pending bytes: reject it before the
            // buffer is touched.
            return Err(protocol_error(format!(
                "PSRP fragment {fragment_id} restarts object {object_id} before it ended"
            )));
        }
        if fresh {
            // The first fragment of an object must carry the start flag: an
            // end-only fragment would fabricate a message out of thin air.
            if !start {
                return Err(protocol_error(format!(
                    "PSRP fragment {fragment_id} for a new object {object_id} has no start flag"
                )));
            }
            if self.buffers.len() >= MAX_PSRP_OBJECTS {
                return Err(protocol_error("PSRP pending object count exceeds limit"));
            }
        }
        let pending_bytes: usize = self.buffers.values().map(|buffer| buffer.data.len()).sum();
        if pending_bytes + data.len() > MAX_PENDING_BYTES {
            return Err(protocol_error("PSRP pending reassembly data exceeds limit"));
        }
        let buffer = self.buffers.entry(object_id).or_insert(ObjectBuffer {
            data: Vec::new(),
            next_id: 0,
            fragments: 0,
        });
        if fragment_id != buffer.next_id {
            return Err(protocol_error(format!(
                "PSRP fragment id {fragment_id} does not match expected id {}",
                buffer.next_id
            )));
        }
        buffer.next_id += 1;
        buffer.fragments += 1;
        if buffer.fragments > MAX_FRAGMENTS {
            return Err(protocol_error("PSRP fragment count exceeds limit"));
        }
        let total = buffer.data.len() + data.len();
        if total > MAX_PSRP_MESSAGE {
            return Err(protocol_error("reassembled PSRP message exceeds 16 MiB limit"));
        }

        if start && end {
            self.buffers.remove(&object_id);
            return Ok(Some(data.to_vec()));
        }
        if start {
            buffer.data.clear();
            buffer.data.extend_from_slice(data);
            return Ok(None);
        }
        buffer.data.extend_from_slice(data);
        if end {
            let buffer = self.buffers.remove(&object_id).expect("buffer checked");
            return Ok(Some(buffer.data));
        }
        Ok(None)
    }
}

impl Default for Defragmenter {
    fn default() -> Self {
        Self::new()
    }
}

/// Decode a base64 `Stream` payload into raw fragment bytes. Some servers
/// pack several individually-padded base64 segments into one element; the
/// decoder tolerates that and returns the concatenated bytes.
pub(crate) fn decode_base64_stream(encoded: &str) -> Result<Vec<u8>> {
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
    Ok(decoded)
}

/// Split decoded `Stream` bytes into individual packed fragments by walking
/// 21-byte fragment headers (flags at byte 16, data length at bytes 17..21).
fn split_fragments(mut data: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut fragments = Vec::new();
    while !data.is_empty() {
        if data.len() < FRAGMENT_HEADER_LEN {
            return Err(protocol_error(format!(
                "trailing {} bytes after last PSRP fragment",
                data.len()
            )));
        }
        let length = u32::from_be_bytes(data[17..21].try_into().expect("4 bytes")) as usize;
        let end = FRAGMENT_HEADER_LEN + length;
        if end > data.len() {
            return Err(protocol_error("PSRP fragment length exceeds available data"));
        }
        fragments.push(data[..end].to_vec());
        data = &data[end..];
    }
    Ok(fragments)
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
    // No trimming: quick-xml trims each Text event separately, and entity
    // references split a value into several events, so `A &amp; B` would
    // collapse to `A&B`. Formatting whitespace outside captured elements is
    // ignored because only captured elements accumulate text.
    reader.config_mut().trim_text(false);
    let mut stack: Vec<String> = Vec::new();
    // Active capture: (element local name, accumulated text). Values are
    // emitted when the captured element closes, so entity references split
    // into separate events by quick-xml 0.38 cannot truncate a value.
    let mut capture: Option<(String, String)> = None;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                let name = element.local_name();
                let name_string = String::from_utf8_lossy(name.as_ref()).into_owned();
                let capturing = if name.as_ref() == b"S" || name.as_ref() == b"ToString" {
                    let direct_list_item = stack.last().is_some_and(|parent| parent == "LST")
                        || stack.is_empty()
                        || stack.last().is_some_and(|parent| parent == "MS");
                    (name.as_ref() == b"S" && direct_list_item)
                        || name.as_ref() == b"ToString"
                } else {
                    matches!(
                        name.as_ref(),
                        b"I32" | b"I64" | b"U32" | b"U64" | b"B" | b"Db" | b"Sg" | b"DT"
                    ) && (stack.last().is_some_and(|parent| parent == "LST") || stack.is_empty())
                };
                if capturing {
                    capture = Some((name_string.clone(), String::new()));
                }
                stack.push(name_string);
            }
            Ok(quick_xml::events::Event::Text(text)) => {
                if let Some((_, buffer)) = capture.as_mut() {
                    if let Ok(raw) = text.decode() {
                        buffer.push_str(&xml_unescape(&raw));
                    }
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(reference)) => {
                if let Some((_, buffer)) = capture.as_mut() {
                    if let Some(resolved) = resolve_entity(reference.as_ref()) {
                        buffer.push_str(&resolved);
                    }
                }
            }
            Ok(quick_xml::events::Event::End(element)) => {
                if let Some((captured, buffer)) = capture.take() {
                    let name = String::from_utf8_lossy(element.local_name().as_ref()).into_owned();
                    if captured == name && !buffer.is_empty() {
                        values.push(decode_ps_string(&buffer));
                    }
                }
                stack.pop();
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

/// Resolve one XML general entity reference as quick-xml 0.38 delivers it in
/// `Event::GeneralRef` (the content between `&` and `;`, e.g. `amp`, `#38`,
/// `#x26`). Without this, text like `A&amp;B` arrives as three events and a
/// Text-only parser would truncate the value to `A`.
fn resolve_entity(reference: &[u8]) -> Option<String> {
    match reference {
        b"amp" => Some("&".to_string()),
        b"lt" => Some("<".to_string()),
        b"gt" => Some(">".to_string()),
        b"quot" => Some("\"".to_string()),
        b"apos" => Some("'".to_string()),
        _ => {
            let numeric = reference.strip_prefix(b"#")?;
            let digits = if let Some(hex) = numeric
                .strip_prefix(b"x")
                .or_else(|| numeric.strip_prefix(b"X"))
            {
                u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?
            } else {
                std::str::from_utf8(numeric).ok()?.parse().ok()?
            };
            char::from_u32(digits).map(|ch| ch.to_string())
        }
    }
}

/// Extract the exception message from an ERROR_RECORD payload.
fn extract_error_text(payload: &str) -> String {
    let mut reader = Reader::from_str(payload);
    // Whitespace inside the message is content (see `extract_output_text`).
    reader.config_mut().trim_text(false);
    let mut stack: Vec<String> = Vec::new();
    // Accumulate the captured element's text until it closes: entity
    // references arrive as separate `GeneralRef` events in quick-xml 0.38.
    let mut capture: Option<String> = None;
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
                        capture = Some(String::new());
                    }
                }
                stack.push(String::from_utf8_lossy(name.as_ref()).into_owned());
            }
            Ok(quick_xml::events::Event::Text(text)) => {
                if let Some(buffer) = capture.as_mut() {
                    if let Ok(raw) = text.decode() {
                        buffer.push_str(&xml_unescape(&raw));
                    }
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(reference)) => {
                if let Some(buffer) = capture.as_mut() {
                    if let Some(resolved) = resolve_entity(reference.as_ref()) {
                        buffer.push_str(&resolved);
                    }
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                if let Some(buffer) = capture.take() {
                    if !buffer.is_empty() {
                        if message.is_empty() {
                            message = buffer;
                        } else {
                            fallback.push_str(&buffer);
                            fallback.push('\n');
                        }
                    }
                }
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

/// Accumulate the text of the element that was just opened until its end
/// tag, resolving `GeneralRef` entity events along the way.
fn read_element_text(reader: &mut Reader<&[u8]>) -> Option<String> {
    let mut value = String::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Text(text)) => {
                if let Ok(raw) = text.decode() {
                    value.push_str(&xml_unescape(&raw));
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(reference)) => {
                if let Some(resolved) = resolve_entity(reference.as_ref()) {
                    value.push_str(&resolved);
                }
            }
            Ok(quick_xml::events::Event::End(_)) => return Some(value),
            Ok(quick_xml::events::Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

/// Extract an `<S N="name">` string value out of a small CLIXML payload.
fn extract_named_string(payload: &str, wanted_name: &str) -> Option<String> {
    let mut reader = Reader::from_str(payload);
    reader.config_mut().trim_text(false);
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
                        if let Some(value) = read_element_text(&mut reader) {
                            return Some(decode_ps_string(&value));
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
                        if let Some(value) = read_element_text(&mut reader) {
                            return value.trim().parse().ok();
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
/// `expected_command` filters `Stream` elements by their WSMan `CommandId`
/// attribute (the server-assigned command id); `expected_pid` filters the
/// pipeline id embedded in PSRP message headers (client-chosen at
/// CREATE_PIPELINE). They are independent identifiers on the wire.
pub(crate) fn parse_receive(
    xml: &str,
    defragmenter: &mut Defragmenter,
    expected_rpid: Uuid,
    expected_command: Option<Uuid>,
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
                        // Stream-level command filter: ignore output
                        // belonging to a different WSMan command.
                        let foreign = match (expected_command, attr_value(&element, "CommandId")) {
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
                        // Command-level filter, mirroring the Stream one: a
                        // foreign `Done` would terminate the run before our
                        // output arrives, and its ExitCode would overwrite
                        // ours. A state without a CommandId attribute is
                        // accepted (legacy servers, pool-level replies).
                        let foreign =
                            match (expected_command, attr_value(&element, "CommandId")) {
                                (Some(expected), Some(command)) => {
                                    Uuid::parse_str(&command).is_ok_and(|id| id != expected)
                                }
                                _ => false,
                            };
                        in_command_state = !foreign;
                        if !foreign {
                            if let Some(state) = attr_value(&element, "State") {
                                if state.ends_with("/CommandState/Done") {
                                    data.command_done = true;
                                }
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
            Ok(quick_xml::events::Event::GeneralRef(reference)) => {
                if in_stream {
                    if let Some(resolved) = resolve_entity(reference.as_ref()) {
                        stream_text.push_str(&resolved);
                    }
                } else if in_exit_code {
                    // An entity cannot be part of a number; ignore it.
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
    let decoded = decode_base64_stream(chunk)?;
    for fragment in split_fragments(&decoded)? {
        // One Stream chunk can carry fragments of several messages; each
        // completed message is attributed immediately.
        if let Some(complete) = defragmenter.push(&fragment)? {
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
    // [MS-PSRP] lets the server's SESSION_CAPABILITY carry a nil RPID; it
    // only arrives during pool negotiation (no pipeline filter yet) and only
    // sets the protocol version, so accept it there.
    let negotiation_capability =
        message_type == MT_SESSION_CAPABILITY && rpid.is_nil() && expected_pid.is_none();
    if rpid != expected_rpid && !negotiation_capability {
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
            // A terminal state of another pipeline in the same pool must not
            // end this run (or mark it failed).
            if expected_pid.is_some_and(|expected| pid != expected) {
                return Ok(());
            }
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
    // Untrimmed: entity references split one value into several events, and
    // per-event trimming would drop the spaces around them. Each complete
    // value is trimmed once when its element closes.
    reader.config_mut().trim_text(false);
    let mut in_reason = false;
    let mut current: Option<String> = None;
    let mut values: Vec<String> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => match element.local_name().as_ref() {
                b"Reason" => in_reason = true,
                b"Text" if in_reason => current = Some(String::new()),
                b"Value" if !in_reason => current = Some(String::new()),
                _ => {}
            },
            Ok(quick_xml::events::Event::Text(text)) => {
                if let Some(value) = current.as_mut() {
                    if let Ok(raw) = text.decode() {
                        value.push_str(&xml_unescape(&raw));
                    }
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(reference)) => {
                if let Some(value) = current.as_mut() {
                    if let Some(resolved) = resolve_entity(reference.as_ref()) {
                        value.push_str(&resolved);
                    }
                }
            }
            Ok(quick_xml::events::Event::End(element)) => match element.local_name().as_ref() {
                b"Reason" => in_reason = false,
                b"Text" | b"Value" => {
                    if let Some(value) = current.take() {
                        let value = value.trim();
                        if !value.is_empty() {
                            values.push(value.to_string());
                        }
                    }
                }
                _ => {}
            },
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }
    if values.is_empty() {
        None
    } else {
        // Separators only between separate values, never inside one.
        Some(values.join(": "))
    }
}

/// Numeric `Code` of a WSMan fault detail (e.g. `2150858793` for a Receive
/// operation timeout), if present.
pub(crate) fn parse_fault_code(xml: &str) -> Option<u32> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element))
            | Ok(quick_xml::events::Event::Empty(element)) => {
                if element.local_name().as_ref() == b"WSManFault" {
                    return attr_value(&element, "Code").and_then(|code| code.parse().ok());
                }
            }
            Ok(quick_xml::events::Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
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
/// The PowerShell resource URI hosts the whole PSRP session: the shell is
/// created against it and every follow-up operation (Command, Send, Receive,
/// Signal, Delete) addresses it (pypsrp `RunspacePool` shell).
pub(crate) const RESOURCE_POWERSHELL: &str =
    "http://schemas.microsoft.com/powershell/Microsoft.PowerShell";
/// Namespace of the PSRP `creationXml` element inside the Create body.
pub(crate) const NS_PWSH: &str = "http://schemas.microsoft.com/powershell";
pub(crate) const PS_PROTOCOL_VERSION: &str = "2.3";
pub(crate) const SIGNAL_TERMINATE: &str =
    "http://schemas.microsoft.com/wbem/wsman/1/windows/shell/signal/terminate";

fn envelope_header(
    action: &str,
    to: &str,
    session_id: Option<Uuid>,
    option_set: Option<&str>,
) -> String {
    let message_id = Uuid::new_v4();
    let mut header = format!(
        "<s:Header>\
           <wsa:To>{to}</wsa:To>\
           <wsa:ReplyTo><wsa:Address s:mustUnderstand=\"true\">http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</wsa:Address></wsa:ReplyTo>\
           <wsa:MessageID>urn:uuid:{message_id}</wsa:MessageID>\
           <wsa:Action s:mustUnderstand=\"true\">{action}</wsa:Action>\
           <wsman:ResourceURI s:mustUnderstand=\"true\">{RESOURCE_POWERSHELL}</wsman:ResourceURI>"
    );
    if let Some(session_id) = session_id {
        header.push_str(&format!(
            "<wsmv:SessionId s:mustUnderstand=\"false\">urn:uuid:{session_id}</wsmv:SessionId>"
        ));
    }
    if let Some(option_set) = option_set {
        header.push_str(option_set);
    }
    // Not closed here: callers append the SelectorSet (which belongs inside
    // the SOAP Header) before `wrap_envelope` adds the closing tag.
    header
}

fn option_set(options: &[(&str, &str, bool)]) -> String {
    let mut set = String::from("<wsman:OptionSet>");
    for (name, value, must_comply) in options {
        set.push_str(&format!(
            "<wsman:Option Name=\"{name}\"{must_comply}>{value}</wsman:Option>",
            must_comply = if *must_comply { " MustComply=\"true\"" } else { "" },
        ));
    }
    set.push_str("</wsman:OptionSet>");
    set
}

fn selector_set(shell_id: &str) -> String {
    format!(
        "<wsman:SelectorSet><wsman:Selector Name=\"ShellId\">{shell_id}</wsman:Selector></wsman:SelectorSet>"
    )
}

fn wrap_envelope(header: String, body: String) -> String {
    format!(
        "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:wsa=\"{NS_WSA}\" xmlns:wsman=\"{NS_WSMAN}\" \
         xmlns:wsmv=\"{NS_WSMV}\" xmlns:rsp=\"{NS_RSP}\">{header}</s:Header><s:Body>{body}</s:Body></s:Envelope>"
    )
}

/// WSMan Create: open the persistent shell that carries the PSRP runspace
/// pool. `shell_id` is the client-chosen runspace pool id; `creation_xml_b64`
/// is the base64 of the packed SESSION_CAPABILITY (+ INIT_RUNSPACEPOOL)
/// fragment that seeds the pool ([MS-PSRP] 3.1.4.1, pypsrp
/// `RunspacePool.open`).
pub(crate) fn create_shell_envelope(
    url: &str,
    shell_id: &str,
    creation_xml_b64: &str,
    session_id: Uuid,
) -> String {
    let options = option_set(&[("protocolversion", PS_PROTOCOL_VERSION, true)]);
    let header = envelope_header(ACTION_CREATE, url, Some(session_id), Some(&options));
    let body = format!(
        "<rsp:Shell ShellId=\"{shell_id}\">\
           <rsp:InputStreams>stdin pr</rsp:InputStreams>\
           <rsp:OutputStreams>stdout</rsp:OutputStreams>\
           <creationXml xmlns=\"{NS_PWSH}\">{creation_xml_b64}</creationXml>\
         </rsp:Shell>"
    );
    wrap_envelope(header, body)
}

/// WSMan Delete: close the persistent shell.
pub(crate) fn delete_shell_envelope(url: &str, shell_id: &str, session_id: Uuid) -> String {
    let header = envelope_header(ACTION_DELETE, url, Some(session_id), None);
    let header = format!("{header}{}", selector_set(shell_id));
    wrap_envelope(header, String::new())
}

/// WSMan Command: start one PowerShell pipeline. The first fragment of the
/// CREATE_PIPELINE message rides in `rsp:Arguments`; the pipeline id is the
/// `CommandId` attribute (pypsrp `PowerShell._invoke` → `Shell.command`).
pub(crate) fn command_line_envelope(
    url: &str,
    shell_id: &str,
    pipeline_id: Uuid,
    first_fragment_b64: &str,
    session_id: Uuid,
) -> String {
    let options = option_set(&[("WINRS_SKIP_CMD_SHELL", "FALSE", false)]);
    let header = envelope_header(ACTION_COMMAND, url, Some(session_id), Some(&options));
    let header = format!("{header}{}", selector_set(shell_id));
    let body = format!(
        "<rsp:CommandLine CommandId=\"{pipeline_id}\">\
           <rsp:Command></rsp:Command>\
           <rsp:Arguments>{first_fragment_b64}</rsp:Arguments>\
         </rsp:CommandLine>"
    );
    wrap_envelope(header, body)
}

/// `xs:duration` for a WSMan `OperationTimeout` (`PT1.500S`).
pub(crate) fn xml_duration(duration: std::time::Duration) -> String {
    format!("PT{}.{:03}S", duration.as_secs(), duration.subsec_millis())
}

/// WSMan Receive: poll the given pipeline's streams, or the pool when `pid`
/// is `None` (pypsrp `RunspacePool._receive`).
pub(crate) fn receive_envelope(
    url: &str,
    shell_id: &str,
    pid: Option<Uuid>,
    session_id: Uuid,
    operation_timeout: std::time::Duration,
) -> String {
    let header = envelope_header(ACTION_RECEIVE, url, Some(session_id), None);
    // Bound how long one Receive waits server-side on a quiet command: after
    // the operation timeout the server answers with fault 2150858793, which
    // the client retries while the command budget lasts. The caller derives
    // the value from the remaining budget, so a Receive never outlives it.
    let header = format!(
        "{header}<wsman:OperationTimeout>{}</wsman:OperationTimeout>",
        xml_duration(operation_timeout)
    );
    let header = format!("{header}{}", selector_set(shell_id));
    let command_id = pid
        .map(|pid| format!(" CommandId=\"{pid}\""))
        .unwrap_or_default();
    let body = format!(
        "<rsp:Receive><rsp:DesiredStream{command_id}>stdout</rsp:DesiredStream></rsp:Receive>"
    );
    wrap_envelope(header, body)
}

/// WSMan Signal: terminate the given pipeline.
pub(crate) fn signal_envelope(url: &str, shell_id: &str, pid: Uuid, session_id: Uuid) -> String {
    let header = envelope_header(ACTION_SIGNAL, url, Some(session_id), None);
    let header = format!("{header}{}", selector_set(shell_id));
    let body = format!(
        "<rsp:Signal CommandId=\"{pid}\"><rsp:Code>{SIGNAL_TERMINATE}</rsp:Code></rsp:Signal>"
    );
    wrap_envelope(header, body)
}

/// WSMan Send: write remaining PSRP fragments into the pipeline's stdin
/// stream (pypsrp `Shell.send`).
pub(crate) fn send_envelope(url: &str, shell_id: &str, pid: Uuid, base64_payload: &str, session_id: Uuid) -> String {
    let header = envelope_header(ACTION_SEND, url, Some(session_id), None);
    let header = format!("{header}{}", selector_set(shell_id));
    let body = format!(
        "<rsp:Send><rsp:Stream Name=\"stdin\" CommandId=\"{pid}\">{base64_payload}</rsp:Stream></rsp:Send>"
    );
    wrap_envelope(header, body)
}

/// Parse the ShellId out of a Create response (attribute, or child element
/// as some servers return it).
pub(crate) fn parse_create_response(xml: &str) -> Result<String> {
    find_element_attribute(xml, b"Shell", "ShellId")
        .or_else(|| find_element_text(xml, b"ShellId"))
        .ok_or_else(|| protocol_error("Create response carries no rsp:Shell ShellId"))
}

/// Parse the pipeline (Command) id out of a Command response. pypsrp reads
/// the `rsp:CommandId` child element of `rsp:CommandResponse`; the attribute
/// form is accepted as a fallback.
pub(crate) fn parse_command_response(xml: &str) -> Result<Uuid> {
    let id = find_element_text(xml, b"CommandId")
        .or_else(|| find_element_attribute(xml, b"CommandResponse", "CommandId"))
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

/// Text of the first child element with the given local name.
fn find_element_text(xml: &str, element: &[u8]) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(start)) => {
                if start.local_name().as_ref() == element {
                    return read_element_text(&mut reader).filter(|value| !value.is_empty());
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

/// CLIXML payload for SESSION_CAPABILITY: advertise protocol 2.3 with the
/// PS/serialization versions pypsrp sends.
pub(crate) fn session_capability_payload() -> Vec<u8> {
    b"<Obj RefId=\"0\"><MS>\
        <S N=\"protocolversion\">2.3</S>\
        <S N=\"PSVersion\">2.0</S>\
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

    /// Wrap a PSRP message the way a server puts it on the wire: the complete
    /// packed message (40-byte header with destination CLIENT + payload) is
    /// the data of one start+end fragment, base64-encoded by the caller.
    fn server_message(message_type: u32, rpid: Uuid, pid: Uuid, payload: &[u8]) -> Vec<u8> {
        let mut message = Vec::new();
        message.extend_from_slice(&1u32.to_le_bytes()); // destination CLIENT
        message.extend_from_slice(&message_type.to_le_bytes());
        message.extend_from_slice(&rpid.to_bytes_le());
        message.extend_from_slice(&pid.to_bytes_le());
        message.extend_from_slice(payload);
        psrp_single_fragment(0, &message)
    }

    #[test]
    fn defrag_reassembles_fragmented_message() {
        let message = b"fragmented-output-payload";
        let first = &message[..10];
        let second = &message[10..];
        let frag1 = pack_fragment(7, 0, first, true, false);
        let frag2 = pack_fragment(7, 1, second, false, true);
        let mut defrag = Defragmenter::new();
        assert!(defrag.push(&frag1).unwrap().is_none());
        let complete = defrag.push(&frag2).unwrap().expect("reassembled");
        assert_eq!(complete, message);
    }

    #[test]
    fn defrag_single_start_end_fragment_completes_immediately() {
        let message = b"solo";
        let frag = pack_fragment(3, 0, message, true, true);
        let mut defrag = Defragmenter::new();
        let complete = defrag.push(&frag).unwrap().expect("complete");
        assert_eq!(complete, message);
        // The object buffer must not leak.
        assert!(defrag.push(&frag).unwrap().is_some());
    }

    #[test]
    fn defrag_rejects_out_of_order_fragment() {
        let message = b"abcdef";
        let frag1 = pack_fragment(7, 0, &message[..3], true, false);
        let frag2 = pack_fragment(7, 1, &message[3..], false, true);
        let mut defrag = Defragmenter::new();
        // End fragment first, before any start for this object.
        let err = defrag.push(&frag2).unwrap_err();
        assert!(err.to_string().contains("no start flag"), "{err}");
        // The start then completes the message normally.
        assert!(defrag.push(&frag1).unwrap().is_none());
        assert_eq!(defrag.push(&frag2).unwrap().unwrap(), message.to_vec());
    }

    #[test]
    fn defrag_rejects_duplicate_fragment() {
        let message = b"xyz";
        let frag = pack_fragment(9, 0, message, true, false);
        let mut defrag = Defragmenter::new();
        defrag.push(&frag).unwrap();
        let err = defrag.push(&frag).unwrap_err();
        // A duplicate start fragment is caught as a restart of the pending
        // object, before its buffer is touched.
        assert!(err.to_string().contains("restarts object"), "{err}");
        let middle = pack_fragment(9, 1, b"m", false, false);
        defrag.push(&middle).unwrap();
        let err = defrag.push(&middle).unwrap_err();
        assert!(err.to_string().contains("does not match expected"), "{err}");
    }

    #[test]
    fn defrag_rejects_truncated_message() {
        let payload = b"hello";
        let frag0 = pack_fragment(9, 0, payload, true, false);
        // Fragment id 2 arrives while id 1 is missing.
        let frag2 = pack_fragment(9, 2, b"!", false, true);
        let mut defrag = Defragmenter::new();
        defrag.push(&frag0).unwrap();
        let err = defrag.push(&frag2).unwrap_err();
        assert!(err.to_string().contains("does not match expected"), "{err}");
    }

    #[test]
    fn fragment_message_splits_and_fragment_messages_packs() {
        let msg = vec![7u8; FRAGMENT_DATA_MAX + 100];
        let fragments = fragment_message(1, &msg);
        assert_eq!(fragments.len(), 2);
        assert_eq!(
            u32::from_be_bytes(fragments[0][17..21].try_into().unwrap()) as usize,
            FRAGMENT_DATA_MAX
        );
        // Reassemble through the defragmenter.
        let mut defrag = Defragmenter::new();
        let mut complete = None;
        for fragment in &fragments {
            complete = defrag.push(fragment).unwrap();
        }
        assert_eq!(complete.unwrap(), msg);

        // Two small messages share one fragment stream (pool-open shape);
        // on the wire their packed fragments travel concatenated (the
        // creationXml payload).
        let cap = b"capability-bytes".to_vec();
        let init = b"init-bytes".to_vec();
        // Pool seed messages each get their own object id, mirroring pypsrp's
        // per-fragment outgoing_counter allocation.
        let stream = fragment_messages(&[(1, cap.clone()), (2, init.clone())]);
        let mut wire = Vec::new();
        for packed in &stream {
            wire.extend_from_slice(packed);
        }
        // Object ids are embedded at wire offset 0 (big-endian u64).
        assert_eq!(u64::from_be_bytes(wire[0..8].try_into().unwrap()), 1);
        let second_msg = stream[0].len();
        assert_eq!(
            u64::from_be_bytes(wire[second_msg..second_msg + 8].try_into().unwrap()),
            2
        );
        let fragments = split_fragments(&wire).unwrap();
        let mut defrag = Defragmenter::new();
        let first = defrag.push(&fragments[0]).unwrap().expect("first message");
        assert_eq!(first, cap);
        let second = defrag.push(&fragments[1]).unwrap().expect("second message");
        assert_eq!(second, init);
    }

    /// Wire fixture independently built from pypsrp 0.9.1's
    /// `Fragment.pack` layout (`powershell.py`): `>Q object_id`,
    /// `>Q fragment_id`, one flags byte (0x1 start / 0x2 end), `>I len`,
    /// payload. A full single-fragment message is header + payload.
    fn pypsrp_fixture(object_id: u64, fragment_id: u64, start: bool, end: bool, data: &[u8]) -> Vec<u8> {
        let mut flags = 0u8;
        if start {
            flags |= 0x1;
        }
        if end {
            flags |= 0x2;
        }
        let mut packed = Vec::new();
        packed.extend_from_slice(&object_id.to_be_bytes());
        packed.extend_from_slice(&fragment_id.to_be_bytes());
        packed.push(flags);
        packed.extend_from_slice(&(data.len() as u32).to_be_bytes());
        packed.extend_from_slice(data);
        packed
    }

    #[test]
    fn defrag_matches_pypsrp_wire_fixture() {
        // Single-fragment message: id 7 / fragment 0 / start+end.
        let msg = b"hello powershell".to_vec();
        let wire = pypsrp_fixture(7, 0, true, true, &msg);
        let mut defrag = Defragmenter::new();
        assert_eq!(defrag.push(&wire).unwrap(), Some(msg));

        // Multi-fragment message split across two wire fragments.
        let payload: Vec<u8> = (0..=255u8).collect();
        let (head, tail) = payload.split_at(100);
        let wire_head = pypsrp_fixture(9, 0, true, false, head);
        let wire_tail = pypsrp_fixture(9, 1, false, true, tail);
        let mut defrag = Defragmenter::new();
        assert!(defrag.push(&wire_head).unwrap().is_none());
        assert_eq!(defrag.push(&wire_tail).unwrap(), Some(payload.to_vec()));

        // Pool seed shape: two small messages under distinct object ids,
        // packed fragments concatenated in one stream (creationXml payload).
        let cap = b"capability-bytes".to_vec();
        let init = b"init-bytes".to_vec();
        let mut stream = pypsrp_fixture(1, 0, true, true, &cap);
        stream.extend_from_slice(&pypsrp_fixture(2, 0, true, true, &init));
        let fragments = split_fragments(&stream).unwrap();
        let mut defrag = Defragmenter::new();
        assert_eq!(defrag.push(&fragments[0]).unwrap(), Some(cap));
        assert_eq!(defrag.push(&fragments[1]).unwrap(), Some(init));
    }

    #[test]
    fn pack_fragment_matches_pypsrp_fixture() {
        let data = b"sample".to_vec();
        let ours = fragment_message(42, &data);
        assert_eq!(ours.len(), 1);
        assert_eq!(ours[0], pypsrp_fixture(42, 0, true, true, &data));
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
        let data = parse_receive(&xml, &mut defrag, rpid, Some(pid), Some(pid)).unwrap();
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
        let data = parse_receive(&xml, &mut defrag, rpid, Some(mine), Some(mine)).unwrap();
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
        let data = parse_receive(&xml, &mut defrag, rpid, None, None).unwrap();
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
        // Windows answers with a ShellId child element rather than attribute.
        let create_child = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:Shell><rsp:ShellId>{shell_id}</rsp:ShellId></rsp:Shell>\
             </s:Body></s:Envelope>"
        );
        assert_eq!(parse_create_response(&create_child).unwrap(), shell_id.to_string());
        // pypsrp reads the rsp:CommandId child element of rsp:CommandResponse.
        let command = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:CommandResponse><rsp:CommandId>{pid}</rsp:CommandId></rsp:CommandResponse>\
             </s:Body></s:Envelope>"
        );
        assert_eq!(parse_command_response(&command).unwrap(), pid);
        // The attribute form is accepted as a fallback.
        let command_attr = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:CommandResponse CommandId=\"{pid}\"/>\
             </s:Body></s:Envelope>"
        );
        assert_eq!(parse_command_response(&command_attr).unwrap(), pid);
    }

    #[test]
    fn create_envelope_carries_creation_xml_and_pool_options() {
        let envelope = create_shell_envelope(
            "https://host:5986/wsman",
            "11111111-2222-3333-4444-555555555555",
            "Y3JlYXRpb24=",
            Uuid::new_v4(),
        );
        assert!(envelope.contains(&format!("<wsman:ResourceURI s:mustUnderstand=\"true\">{RESOURCE_POWERSHELL}</wsman:ResourceURI>")), "{envelope}");
        assert!(envelope.contains("Name=\"protocolversion\" MustComply=\"true\">2.3</wsman:Option>"), "{envelope}");
        assert!(envelope.contains("<rsp:Shell ShellId=\"11111111-2222-3333-4444-555555555555\">"), "{envelope}");
        assert!(envelope.contains("<rsp:InputStreams>stdin pr</rsp:InputStreams>"), "{envelope}");
        assert!(envelope.contains("<rsp:OutputStreams>stdout</rsp:OutputStreams>"), "{envelope}");
        assert!(envelope.contains("<creationXml xmlns=\"http://schemas.microsoft.com/powershell\">Y3JlYXRpb24=</creationXml>"), "{envelope}");
    }

    #[test]
    fn command_line_envelope_carries_arguments_and_skip_cmd_shell() {
        let pid = Uuid::new_v4();
        let envelope = command_line_envelope(
            "https://host:5986/wsman",
            "shell-id",
            pid,
            "Zmlyc3Q=",
            Uuid::new_v4(),
        );
        assert!(envelope.contains(&format!("<rsp:CommandLine CommandId=\"{pid}\">")), "{envelope}");
        assert!(envelope.contains("<rsp:Command></rsp:Command>"), "{envelope}");
        assert!(envelope.contains("<rsp:Arguments>Zmlyc3Q=</rsp:Arguments>"), "{envelope}");
        assert!(envelope.contains("Name=\"WINRS_SKIP_CMD_SHELL\">FALSE</wsman:Option>"), "{envelope}");
        assert!(envelope.contains(&format!("<wsman:ResourceURI s:mustUnderstand=\"true\">{RESOURCE_POWERSHELL}</wsman:ResourceURI>")), "{envelope}");
    }

    #[test]
    fn defrag_rejects_restart_of_pending_object() {
        // A start fragment arriving for an object that is still being
        // reassembled must be refused before the buffer changes (review T27).
        let mut defrag = Defragmenter::new();
        assert!(defrag.push(&pack_fragment(9, 0, b"abc", true, false)).unwrap().is_none());
        let restart = pack_fragment(9, 1, b"xyz", true, false);
        assert!(defrag.push(&restart).is_err());

        let mut defrag = Defragmenter::new();
        assert!(defrag.push(&pack_fragment(9, 0, b"abc", true, false)).unwrap().is_none());
        let restart_and_end = pack_fragment(9, 1, b"xyz", true, true);
        assert!(defrag.push(&restart_and_end).is_err());
    }

    #[test]
    fn clixml_values_keep_whitespace_around_entities() {
        assert_eq!(
            extract_output_text("<S>A &amp; B</S><S>  padded  </S>"),
            vec!["A & B".to_string(), "  padded  ".to_string()]
        );
        let error = "<Obj RefId=\"0\"><MS><Obj N=\"Exception\" RefId=\"1\"><MS>\
                     <S N=\"Message\">path C:\\a &amp; b not found</S></MS></Obj></MS></Obj>";
        assert_eq!(extract_error_text(error), "path C:\\a & b not found");
        assert_eq!(
            extract_named_string("<MS><S N=\"protocolversion\"> 2.3 </S></MS>", "protocolversion")
                .as_deref(),
            Some(" 2.3 ")
        );
    }

    #[test]
    fn fault_reason_is_not_split_at_entities() {
        let xml = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\"><s:Body><s:Fault>\
               <s:Code><s:Value>s:Receiver</s:Value></s:Code>\
               <s:Reason><s:Text xml:lang=\"en-US\">A&amp;B failed</s:Text></s:Reason>\
             </s:Fault></s:Body></s:Envelope>"
        );
        assert_eq!(parse_fault(&xml).as_deref(), Some("s:Receiver: A&B failed"));
    }

    #[test]
    fn foreign_pipeline_state_does_not_end_the_run() {
        let rpid = Uuid::new_v4();
        let mine = Uuid::new_v4();
        let other = Uuid::new_v4();
        let state = server_message(
            MT_PIPELINE_STATE,
            rpid,
            other,
            b"<Obj RefId=\"0\"><MS><I32 N=\"PipelineState\">5</I32></MS></Obj>",
        );
        let xml = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:ReceiveResponse><rsp:Stream Name=\"stdout\">{}</rsp:Stream></rsp:ReceiveResponse>\
             </s:Body></s:Envelope>",
            base64(&state)
        );
        let mut defrag = Defragmenter::new();
        let data = parse_receive(&xml, &mut defrag, rpid, None, Some(mine)).unwrap();
        assert!(data.pipeline_state.is_none());
        assert!(data.failure.is_none());
        assert!(!data.is_terminal());
    }

    #[test]
    fn receive_envelope_carries_operation_timeout() {
        let envelope = receive_envelope(
            "https://h:5986/wsman",
            "SHELL",
            None,
            Uuid::nil(),
            std::time::Duration::from_millis(1500),
        );
        assert!(
            envelope.contains("<wsman:OperationTimeout>PT1.500S</wsman:OperationTimeout>"),
            "{envelope}"
        );
    }

    #[test]
    fn nil_rpid_session_capability_sets_protocol_version_during_negotiation() {
        let rpid = Uuid::new_v4();
        let capability = server_message(
            MT_SESSION_CAPABILITY,
            Uuid::nil(),
            Uuid::nil(),
            b"<Obj RefId=\"0\"><MS><S N=\"protocolversion\">2.2</S></MS></Obj>",
        );
        let xml = format!(
            "<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:rsp=\"{NS_RSP}\"><s:Body>\
               <rsp:ReceiveResponse><rsp:Stream Name=\"stdout\">{}</rsp:Stream></rsp:ReceiveResponse>\
             </s:Body></s:Envelope>",
            base64(&capability)
        );
        let data = parse_receive(&xml, &mut Defragmenter::new(), rpid, None, None).unwrap();
        assert_eq!(data.protocol_version.as_deref(), Some("2.2"));
        // Outside negotiation (a pipeline filter is set) it stays foreign.
        let data = parse_receive(&xml, &mut Defragmenter::new(), rpid, None, Some(Uuid::new_v4())).unwrap();
        assert!(data.protocol_version.is_none());
    }
}
