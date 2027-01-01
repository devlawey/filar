//! File viewer of the file panels (`F3` in Ctrl+G, #823): read-only view of
//! one local or remote file.
//!
//! This module is the document model and the key handling. The bytes are read
//! by the runner through `FileTransfer::stat` / `open_read` ([`read_document`])
//! and live only in memory: they are never written to disk, logged, exported
//! or sent to the model, so every `Debug` here leaves them out.

use std::ops::Range;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use filar_transport::{EntryKind, FileTransfer};
use tokio::io::AsyncReadExt;
use tokio_util::sync::{CancellationToken, DropGuard};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::file_panels::Side;
use crate::ui::text::{display_command, is_renderable};

/// Most bytes of a file the viewer reads; the rest is cut with a notice.
pub const VIEW_LIMIT: usize = 8 * 1024 * 1024;

/// Bytes per row of a hex dump.
pub const HEX_ROW: usize = 16;

/// Columns `←` / `→` move a long line.
const H_STEP: usize = 8;

/// Rows one wheel notch moves.
const WHEEL: isize = 3;

/// What is shown: text with control characters made visible, or raw bytes.
enum Body {
    /// Display text and the byte offset each of its lines starts at.
    Text { text: String, lines: Vec<u32> },
    /// A file with NUL bytes, shown as a hex dump.
    Hex(Vec<u8>),
}

/// A file read for viewing.
pub struct Document {
    body: Body,
    /// Bytes read.
    pub read: u64,
    /// Size the filesystem reports; 0 or stale for `/proc` and growing files.
    pub reported: u64,
    /// Only the beginning was read.
    pub truncated: bool,
    /// Every line ends with CRLF.
    pub crlf: bool,
    /// The file starts with a UTF-8 byte-order mark.
    pub bom: bool,
    /// Some bytes were not valid UTF-8 and were replaced.
    pub lossy: bool,
}

impl std::fmt::Debug for Document {
    /// Never prints the content of the file.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("read", &self.read)
            .field("truncated", &self.truncated)
            .field("binary", &self.is_binary())
            .finish_non_exhaustive()
    }
}

/// Characters a reader cannot see but should know about: they hide or reorder
/// text. The joiners (U+200C, U+200D) are left alone, scripts need them.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// One line as it is drawn: control and invisible characters become visible
/// stand-ins, tabs become spaces. With `legacy` (the old Windows console)
/// characters it cannot draw become `?` of the same width.
fn display_line(line: &str, legacy: bool) -> String {
    let marked = if line.chars().any(|c| is_invisible(c) || (legacy && !is_renderable(c))) {
        let mut out = String::with_capacity(line.len());
        for c in line.chars() {
            if is_invisible(c) {
                out.push_str(&format!("<U+{:04X}>", c as u32));
            } else if legacy && !c.is_control() && !is_renderable(c) {
                let width = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                out.push_str(&"?".repeat(width));
            } else {
                out.push(c);
            }
        }
        out
    } else {
        line.to_string()
    };
    display_command(&marked)
}

impl Document {
    /// Build the view of `bytes`, the whole file or (`truncated`) its start.
    pub fn new(bytes: Vec<u8>, reported: u64, truncated: bool, legacy: bool) -> Self {
        let read = bytes.len() as u64;
        if bytes.contains(&0) {
            return Self {
                body: Body::Hex(bytes),
                read,
                reported,
                truncated,
                crlf: false,
                bom: false,
                lossy: false,
            };
        }
        let mut bytes = bytes.as_slice();
        if truncated {
            // The cut may split a character: that is not broken UTF-8.
            if let Err(e) = std::str::from_utf8(bytes) {
                if e.error_len().is_none() {
                    bytes = &bytes[..e.valid_up_to()];
                }
            }
        }
        let decoded = String::from_utf8_lossy(bytes);
        let lossy = matches!(decoded, std::borrow::Cow::Owned(_));
        let bom = decoded.starts_with('\u{feff}');
        let source = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
        // A file with CRLF throughout is named in the header; a stray CR among
        // LF lines stays visible as ^M.
        let breaks = source.matches('\n').count();
        let crlf = breaks > 0 && source.matches("\r\n").count() == breaks;
        let mut text = String::with_capacity(source.len());
        let mut lines = Vec::with_capacity(breaks + 1);
        for raw in source.split_inclusive('\n') {
            lines.push(text.len() as u32);
            let line = raw.strip_suffix('\n');
            let ended = line.is_some();
            let mut line = line.unwrap_or(raw);
            if ended && crlf {
                line = line.strip_suffix('\r').unwrap_or(line);
            }
            text.push_str(&display_line(line, legacy));
            if ended {
                text.push('\n');
            }
        }
        Self {
            body: Body::Text { text, lines },
            read,
            reported,
            truncated,
            crlf,
            bom,
            lossy,
        }
    }

    /// Whether the file is shown as a hex dump.
    pub fn is_binary(&self) -> bool {
        matches!(self.body, Body::Hex(_))
    }

    /// Lines of text (0 for a binary file).
    pub fn line_count(&self) -> usize {
        match &self.body {
            Body::Text { lines, .. } => lines.len(),
            Body::Hex(_) => 0,
        }
    }

    /// Searchable length: bytes of the display text or of the file.
    fn len(&self) -> usize {
        match &self.body {
            Body::Text { text, .. } => text.len(),
            Body::Hex(b) => b.len(),
        }
    }

    /// First match of `query` (case-insensitive) starting in `range`.
    fn find(&self, query: &str, range: Range<usize>) -> Option<Range<usize>> {
        self.matches(query, range).next()
    }

    /// Last match of `query` starting in `range`.
    fn rfind(&self, query: &str, range: Range<usize>) -> Option<Range<usize>> {
        self.matches(query, range).last()
    }

    /// Matches of `query` starting in `range`, which must lie on character
    /// boundaries of the text.
    fn matches<'a>(
        &'a self,
        query: &str,
        range: Range<usize>,
    ) -> Box<dyn Iterator<Item = Range<usize>> + 'a> {
        if query.is_empty() || range.start >= range.end {
            return Box::new(std::iter::empty());
        }
        match &self.body {
            Body::Text { text, .. } => {
                let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
                let base = range.start;
                Box::new(text[range].char_indices().filter_map(move |(i, _)| {
                    let at = base + i;
                    match_len(&text[at..], &needle).map(|n| at..at + n)
                }))
            }
            Body::Hex(bytes) => {
                let needle = query.as_bytes().to_vec();
                Box::new(range.filter_map(move |at| {
                    let end = at + needle.len();
                    bytes
                        .get(at..end)
                        .is_some_and(|w| w.eq_ignore_ascii_case(&needle))
                        .then_some(at..end)
                }))
            }
        }
    }
}

/// Length of the match of `needle` (lowercase) at the start of `text`.
fn match_len(text: &str, needle: &[char]) -> Option<usize> {
    let mut matched = 0;
    for (i, c) in text.char_indices() {
        for l in c.to_lowercase() {
            if needle.get(matched) != Some(&l) {
                return None;
            }
            matched += 1;
        }
        if matched == needle.len() {
            return Some(i + c.len_utf8());
        }
    }
    None
}

/// Progress of a read, sent while it goes on.
pub type ReadProgress<'a> = &'a (dyn Fn(u64, u64) + Send + Sync);

/// Read up to `limit` bytes of the regular file `path`. Returns the bytes, the
/// size the filesystem reports and whether the file goes on past `limit`.
///
/// Folders, devices, pipes and sockets are refused before they are opened:
/// opening a pipe would wait for a writer. The reported size is not trusted,
/// `/proc` files report 0.
pub async fn read_limited(
    ft: &dyn FileTransfer,
    path: &str,
    limit: usize,
    progress: ReadProgress<'_>,
) -> Result<(Vec<u8>, u64, bool), String> {
    let meta = ft
        .stat(path)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no such file (or the link is broken)")?;
    match meta.kind {
        EntryKind::File => {}
        EntryKind::Dir => return Err("it is a folder".into()),
        EntryKind::Symlink | EntryKind::Other => {
            return Err("it is not a regular file (a device, pipe or socket)".into())
        }
    }
    let mut reader = ft.open_read(path).await.map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("read {path}: {e}"))?;
        if n == 0 {
            return Ok((bytes, meta.size, false));
        }
        let room = limit - bytes.len();
        bytes.extend_from_slice(&buf[..n.min(room)]);
        if n > room {
            return Ok((bytes, meta.size, true));
        }
        progress(bytes.len() as u64, meta.size);
    }
}

/// Read `path` and prepare it for viewing.
pub async fn read_document(
    ft: &dyn FileTransfer,
    path: &str,
    progress: ReadProgress<'_>,
) -> Result<Arc<Document>, String> {
    let (bytes, size, truncated) = read_limited(ft, path, VIEW_LIMIT, progress).await?;
    let legacy = crate::ui::theme::Glyphs::detect().is_ascii();
    // Megabytes of text take a while to prepare: off the event loop.
    tokio::task::spawn_blocking(move || Arc::new(Document::new(bytes, size, truncated, legacy)))
        .await
        .map_err(|e| format!("could not prepare the file: {e}"))
}

/// Where the viewer stands.
#[derive(Debug, Clone)]
pub enum ViewState {
    /// Reading the file.
    Loading {
        /// Bytes read so far.
        read: u64,
        /// Reported size.
        total: u64,
    },
    /// The file could not be read.
    Failed(String),
    /// Shown.
    Ready(Arc<Document>),
}

/// The viewer of one file.
#[derive(Debug, Clone)]
pub struct FileViewer {
    /// Panel the file was opened from.
    pub side: Side,
    /// Host label.
    pub label: String,
    /// Full path.
    pub path: String,
    /// Number of the read; answers for another one are dropped.
    pub generation: u64,
    /// State.
    pub state: ViewState,
    /// First row drawn.
    pub top: usize,
    /// Columns scrolled to the right (without wrapping).
    pub left: usize,
    /// Long lines are wrapped.
    pub wrap: bool,
    /// Search text being typed.
    pub search_input: Option<String>,
    /// Current match, in bytes of the display text or of the file.
    pub hit: Option<Range<usize>>,
    /// Message about the last search.
    pub message: Option<String>,
    query: String,
    /// Wrapped rows: the width they were made for and where each starts.
    wrapped: Option<(usize, Arc<Vec<u32>>)>,
    /// Size of the text area at the last draw.
    view: (usize, usize),
    /// Cancels the read when the viewer goes away.
    _cancel: Arc<DropGuard>,
}

/// Rows of `text` cut to `width` columns, as byte offsets.
fn wrap_rows(text: &str, lines: &[u32], width: usize) -> Vec<u32> {
    let width = width.max(1);
    let mut rows = Vec::with_capacity(lines.len());
    for (i, &start) in lines.iter().enumerate() {
        rows.push(start);
        let end = lines.get(i + 1).map_or(text.len(), |e| *e as usize);
        let line = text[start as usize..end].trim_end_matches('\n');
        if line.is_ascii() {
            rows.extend((width..line.len()).step_by(width).map(|o| start + o as u32));
            continue;
        }
        let mut col = 0;
        for (o, g) in line.grapheme_indices(true) {
            let w = g.width();
            if col + w > width && col > 0 {
                rows.push(start + o as u32);
                col = 0;
            }
            col += w;
        }
    }
    rows
}

impl FileViewer {
    /// A viewer waiting for `path`. The token is cancelled when the viewer is
    /// closed: the reader must stop then.
    pub fn new(side: Side, label: String, path: String, generation: u64) -> (Self, CancellationToken) {
        let cancel = CancellationToken::new();
        let viewer = Self {
            side,
            label,
            path,
            generation,
            state: ViewState::Loading { read: 0, total: 0 },
            top: 0,
            left: 0,
            wrap: false,
            search_input: None,
            hit: None,
            message: None,
            query: String::new(),
            wrapped: None,
            view: (80, 20),
            _cancel: Arc::new(cancel.clone().drop_guard()),
        };
        (viewer, cancel)
    }

    /// The document, once read.
    pub fn document(&self) -> Option<&Arc<Document>> {
        match &self.state {
            ViewState::Ready(d) => Some(d),
            _ => None,
        }
    }

    /// Byte offsets the rows of a text document start at.
    fn starts(&self) -> &[u32] {
        match (&self.state, &self.wrapped) {
            (ViewState::Ready(_), Some((_, rows))) if self.wrap => rows,
            (ViewState::Ready(d), _) => match &d.body {
                Body::Text { lines, .. } => lines,
                Body::Hex(_) => &[],
            },
            _ => &[],
        }
    }

    /// Number of rows in the current layout.
    pub fn row_count(&self) -> usize {
        match self.document().map(|d| &d.body) {
            Some(Body::Hex(b)) => b.len().div_ceil(HEX_ROW),
            _ => self.starts().len(),
        }
    }

    /// Row the byte `offset` is on.
    fn row_of(&self, offset: usize) -> usize {
        match self.document().map(|d| &d.body) {
            Some(Body::Hex(_)) => offset / HEX_ROW,
            _ => self
                .starts()
                .partition_point(|s| *s as usize <= offset)
                .saturating_sub(1),
        }
    }

    /// Byte offset row `row` starts at.
    fn row_start(&self, row: usize) -> usize {
        match self.document().map(|d| &d.body) {
            Some(Body::Hex(_)) => row * HEX_ROW,
            _ => self.starts().get(row).map_or(0, |s| *s as usize),
        }
    }

    /// Text of row `row` and the byte offset it starts at. A hex row is
    /// formatted here and has no offset into the text.
    pub fn row_text(&self, row: usize) -> Option<(std::borrow::Cow<'_, str>, usize)> {
        let doc = self.document()?;
        match &doc.body {
            Body::Text { text, .. } => {
                let starts = self.starts();
                let start = *starts.get(row)? as usize;
                let end = starts.get(row + 1).map_or(text.len(), |e| *e as usize);
                Some((text[start..end].trim_end_matches('\n').into(), start))
            }
            Body::Hex(bytes) => {
                let start = row * HEX_ROW;
                let chunk = bytes.get(start..(start + HEX_ROW).min(bytes.len()))?;
                if chunk.is_empty() {
                    return None;
                }
                Some((hex_row(start, chunk).into(), start))
            }
        }
    }

    /// The part of the current match on row `row`, in bytes of its text.
    pub fn row_hit(&self, row: usize) -> Option<Range<usize>> {
        let hit = self.hit.as_ref()?;
        let (text, start) = self.row_text(row)?;
        let binary = self.document()?.is_binary();
        let len = if binary { HEX_ROW } else { text.len() };
        let from = hit.start.max(start);
        let to = hit.end.min(start + len);
        if from >= to {
            return None;
        }
        let shift = if binary { HEX_TEXT_COL } else { 0 };
        Some(from - start + shift..to - start + shift)
    }

    /// 1-based number of the line on top and the number of lines.
    pub fn line_position(&self) -> (usize, usize) {
        let Some(Body::Text { lines, .. }) = self.document().map(|d| &d.body) else {
            return (0, 0);
        };
        let at = self.row_start(self.top);
        (lines.partition_point(|s| *s as usize <= at), lines.len())
    }

    /// How much of the file is above the bottom edge, in percent.
    pub fn percent(&self) -> usize {
        let rows = self.row_count();
        if rows == 0 {
            return 100;
        }
        (self.top + self.view.1).min(rows) * 100 / rows
    }

    fn max_top(&self) -> usize {
        self.row_count().saturating_sub(self.view.1.max(1))
    }

    /// Fit the layout to a text area of `width` x `height` (called by the
    /// renderer). The text on top stays on top.
    pub fn set_view(&mut self, width: usize, height: usize) {
        self.view = (width.max(1), height.max(1));
        self.relayout();
    }

    fn relayout(&mut self) {
        let anchor = self.row_start(self.top);
        let width = self.view.0;
        if !self.wrap {
            self.wrapped = None;
        } else if self.wrapped.as_ref().map(|(w, _)| *w) != Some(width) {
            self.wrapped = match self.document().map(|d| &d.body) {
                Some(Body::Text { text, lines }) => {
                    Some((width, Arc::new(wrap_rows(text, lines, width))))
                }
                _ => None,
            };
            self.top = self.row_of(anchor);
        }
        self.top = self.top.min(self.max_top());
    }

    fn toggle_wrap(&mut self) {
        let anchor = self.row_start(self.top);
        self.wrap = !self.wrap;
        self.left = 0;
        self.wrapped = None;
        // Between the two layouts `top` counts different rows.
        if self.wrap {
            self.top = 0;
            self.relayout();
        }
        self.top = self.row_of(anchor).min(self.max_top());
    }

    fn scroll(&mut self, delta: isize) {
        self.top = self.top.saturating_add_signed(delta).min(self.max_top());
    }

    /// Wheel over the viewer.
    pub fn wheel(&mut self, up: bool) {
        self.scroll(if up { -WHEEL } else { WHEEL });
    }

    /// Text pasted while the search line is open goes into it.
    pub fn paste(&mut self, text: &str) {
        if let Some(input) = self.search_input.as_mut() {
            input.extend(text.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()));
        }
    }

    /// Look for the query from the current match (or the top row) on, and
    /// around the end of the file.
    fn search(&mut self, forward: bool) {
        let Some(doc) = self.document().cloned() else {
            return;
        };
        if self.query.is_empty() {
            self.search_input = Some(String::new());
            return;
        }
        let len = doc.len();
        let top = self.row_start(self.top);
        let (found, around) = if forward {
            // One character past the last match, so an overlapping one counts.
            let from = match (&self.hit, &doc.body) {
                (Some(h), Body::Text { text, .. }) => {
                    h.start + text[h.start..].chars().next().map_or(0, char::len_utf8)
                }
                (Some(h), Body::Hex(_)) => h.start + 1,
                (None, _) => top,
            };
            match doc.find(&self.query, from..len) {
                Some(f) => (Some(f), false),
                None => (doc.find(&self.query, 0..from.min(len)), true),
            }
        } else {
            let before = self.hit.as_ref().map_or(top, |h| h.start);
            match doc.rfind(&self.query, 0..before) {
                Some(f) => (Some(f), false),
                None => (doc.rfind(&self.query, before..len), true),
            }
        };
        match found {
            Some(hit) => {
                self.message = around.then(|| {
                    if forward {
                        "Search continued from the top".to_string()
                    } else {
                        "Search continued from the end".to_string()
                    }
                });
                self.hit = Some(hit);
                self.show_hit();
            }
            None => {
                self.hit = None;
                self.message = Some(format!("Not found: {}", self.query));
            }
        }
    }

    /// Scroll so that the current match is on screen.
    fn show_hit(&mut self) {
        let Some(hit) = self.hit.clone() else {
            return;
        };
        let (width, height) = self.view;
        let row = self.row_of(hit.start);
        if row < self.top || row >= self.top + height {
            self.top = row.saturating_sub(height / 3).min(self.max_top());
        }
        if self.wrap && !self.document().is_some_and(|d| d.is_binary()) {
            return;
        }
        let Some((col, end)) = self.row_text(row).zip(self.row_hit(row)).map(|((text, _), h)| {
            (text[..h.start].width(), text[..h.end].width())
        }) else {
            return;
        };
        // The last column may hold the "goes on" mark.
        if col < self.left || end > self.left + width.saturating_sub(1) {
            self.left = if end < width { 0 } else { col.saturating_sub(width / 3) };
        }
    }

    /// Handle a key. Returns `true` when the viewer must close.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.search_input.is_some() {
            self.search_key(key);
            return false;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        if matches!(
            key.code,
            KeyCode::Esc | KeyCode::F(3) | KeyCode::Char('q' | 'Q' | 'й' | 'Й')
        ) {
            return true;
        }
        if self.document().is_none() {
            return false;
        }
        self.message = None;
        let page = self.view.1.saturating_sub(1).max(1) as isize;
        match key.code {
            KeyCode::Up | KeyCode::Char('k' | 'л') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j' | 'о') => self.scroll(1),
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(page),
            KeyCode::Home => {
                self.top = 0;
                self.left = 0;
            }
            KeyCode::End => self.top = self.max_top(),
            KeyCode::Left => self.left = self.left.saturating_sub(H_STEP),
            KeyCode::Right if !self.wrap || self.document().is_some_and(|d| d.is_binary()) => {
                let longest = (self.top..self.top + self.view.1)
                    .filter_map(|r| self.row_text(r).map(|(t, _)| t.width()))
                    .max()
                    .unwrap_or(0);
                if self.left + self.view.0 < longest {
                    self.left += H_STEP;
                }
            }
            KeyCode::Char('w' | 'W' | 'ц' | 'Ц') => self.toggle_wrap(),
            // `/` is `.` on the Russian layout; F7 is search in mc.
            KeyCode::Char('/' | '.') | KeyCode::F(7) => self.search_input = Some(String::new()),
            KeyCode::Char('n' | 'т') => self.search(true),
            KeyCode::Char('N' | 'Т') => self.search(false),
            _ => {}
        }
        false
    }

    /// Keys while the search text is typed.
    fn search_key(&mut self, key: KeyEvent) {
        let Some(input) = self.search_input.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.search_input = None,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter => {
                let query = self.search_input.take().unwrap_or_default();
                // An empty line repeats the last search.
                if !query.is_empty() {
                    self.query = query;
                    self.hit = None;
                }
                if !self.query.is_empty() {
                    self.message = None;
                    self.search(true);
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                input.push(c);
            }
            _ => {}
        }
    }
}

/// Column the characters of a hex row start at.
const HEX_TEXT_COL: usize = 8 + 2 + HEX_ROW * 3 + 1 + 1;

/// `00000010  48 65 6c …  Hel…` — one row of a hex dump.
fn hex_row(offset: usize, chunk: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = format!("{offset:08x}  ");
    for i in 0..HEX_ROW {
        if i == HEX_ROW / 2 {
            out.push(' ');
        }
        match chunk.get(i) {
            Some(b) => {
                let _ = write!(out, "{b:02x} ");
            }
            None => out.push_str("   "),
        }
    }
    out.push(' ');
    out.extend(chunk.iter().map(|b| match b {
        0x20..=0x7e => *b as char,
        _ => '.',
    }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn doc(bytes: &[u8]) -> Document {
        Document::new(bytes.to_vec(), bytes.len() as u64, false, false)
    }

    fn viewer(bytes: &[u8], width: usize, height: usize) -> FileViewer {
        let (mut v, _) = FileViewer::new(Side::Left, "local".into(), "/f".into(), 1);
        v.state = ViewState::Ready(Arc::new(doc(bytes)));
        v.set_view(width, height);
        v
    }

    fn rows(v: &FileViewer) -> Vec<String> {
        (0..v.row_count())
            .filter_map(|r| v.row_text(r).map(|(t, _)| t.into_owned()))
            .collect()
    }

    fn type_query(v: &mut FileViewer, q: &str) {
        v.handle_key(key(KeyCode::Char('/')));
        for c in q.chars() {
            v.handle_key(key(KeyCode::Char(c)));
        }
        v.handle_key(key(KeyCode::Enter));
    }

    #[test]
    fn control_characters_are_shown_never_passed_on() {
        let v = viewer("a\x1b[31mred\x07\tx\u{9b}5m\u{202e}z\n".as_bytes(), 80, 5);
        let row = &rows(&v)[0];
        assert!(!row.chars().any(char::is_control), "{row:?}");
        assert!(row.starts_with("a^[[31mred^G"), "{row}");
        assert!(row.contains("\\x9b5m<U+202E>z"), "{row}");
    }

    #[test]
    fn line_ends_bom_and_broken_utf8_are_named() {
        let d = doc("\u{feff}a\r\nb\r\n".as_bytes());
        assert!(d.crlf && d.bom && !d.lossy);
        assert_eq!(d.line_count(), 2);
        assert_eq!(rows(&viewer(b"a\r\nb\nc", 80, 5)), vec!["a^M", "b", "c"]);
        let d = doc(b"caf\xe9\n");
        assert!(d.lossy && !d.is_binary());
    }

    #[test]
    fn a_character_split_by_the_limit_is_not_broken_utf8() {
        let bytes = &"яя".as_bytes()[..3];
        assert!(!Document::new(bytes.to_vec(), 4, true, false).lossy);
        assert!(Document::new(bytes.to_vec(), 3, false, false).lossy);
    }

    #[test]
    fn the_legacy_console_gets_stand_ins_of_the_same_width() {
        assert_eq!(display_line("a漢b", true), "a??b");
        assert_eq!(display_line("a漢b", false), "a漢b");
        assert_eq!(display_line("\x1b漢", true), "^[??");
    }

    #[test]
    fn empty_file_has_no_rows() {
        let mut v = viewer(b"", 80, 5);
        assert_eq!(v.row_count(), 0);
        for code in [KeyCode::End, KeyCode::PageDown, KeyCode::Right, KeyCode::Char('w')] {
            v.handle_key(key(code));
        }
        type_query(&mut v, "x");
        assert_eq!((v.top, v.percent()), (0, 100));
    }

    #[test]
    fn nul_makes_a_hex_dump() {
        let mut bytes = b"\x7fELF\0".to_vec();
        bytes.extend([b'z'; 14]);
        let mut v = viewer(&bytes, 80, 5);
        assert_eq!(v.row_count(), 2);
        let all = rows(&v);
        assert!(all[0].starts_with("00000000  7f 45 4c 46 00"), "{}", all[0]);
        assert_eq!(&all[0][HEX_TEXT_COL..], ".ELF.zzzzzzzzzzz");
        assert_eq!(&all[1][HEX_TEXT_COL..], "zzz");
        type_query(&mut v, "elf");
        assert_eq!(v.row_hit(0), Some(HEX_TEXT_COL + 1..HEX_TEXT_COL + 4));
    }

    #[test]
    fn scrolling_stops_at_both_ends() {
        let text: String = (0..30).map(|i| format!("{i}\n")).collect();
        let mut v = viewer(text.as_bytes(), 80, 10);
        v.handle_key(key(KeyCode::Up));
        assert_eq!(v.top, 0);
        v.handle_key(key(KeyCode::End));
        assert_eq!((v.top, v.percent()), (20, 100));
        v.handle_key(key(KeyCode::Down));
        v.wheel(false);
        assert_eq!(v.top, 20);
        v.wheel(true);
        assert_eq!(v.top, 17);
        v.handle_key(key(KeyCode::PageUp));
        assert_eq!(v.top, 8);
        v.handle_key(key(KeyCode::Home));
        assert_eq!(v.top, 0);
    }

    #[test]
    fn wrapping_respects_widths_and_keeps_the_place() {
        let mut v = viewer("абвгд\n漢字漢\nabcdef\n".as_bytes(), 4, 2);
        v.handle_key(key(KeyCode::Down));
        v.handle_key(key(KeyCode::Char('ц')));
        assert_eq!(rows(&v), vec!["абвг", "д", "漢字", "漢", "abcd", "ef"]);
        assert_eq!(v.top, 2, "the line on top stays on top");
        v.set_view(2, 2);
        assert_eq!(v.row_text(v.top).unwrap().0, "漢");
        v.handle_key(key(KeyCode::Char('w')));
        assert_eq!(v.top, 1);
    }

    #[test]
    fn search_ignores_case_wraps_around_and_goes_back() {
        let mut v = viewer("Ошибка\nok\nбез ошибка\n".as_bytes(), 40, 2);
        type_query(&mut v, "ОШИБКА");
        assert_eq!(v.row_of(v.hit.clone().unwrap().start), 0);
        v.handle_key(key(KeyCode::Char('n')));
        assert_eq!(v.row_of(v.hit.clone().unwrap().start), 2);
        assert!(v.top >= 1, "the match is on screen");
        v.handle_key(key(KeyCode::Char('т')));
        assert_eq!(v.row_of(v.hit.clone().unwrap().start), 0);
        assert!(v.message.as_deref().unwrap().contains("from the top"));
        v.handle_key(key(KeyCode::Char('N')));
        assert_eq!(v.row_of(v.hit.clone().unwrap().start), 2);
        type_query(&mut v, "nope");
        assert!(v.hit.is_none());
        assert_eq!(v.message.as_deref(), Some("Not found: nope"));
    }

    #[test]
    fn a_match_far_right_is_scrolled_to() {
        let line = format!("{}needle{}", "x".repeat(200), "y".repeat(50));
        let mut v = viewer(line.as_bytes(), 40, 5);
        type_query(&mut v, "needle");
        assert!(v.left <= 200 && v.left + 40 > 206, "{}", v.left);
    }

    #[test]
    fn closing_keys_and_search_line() {
        for code in [KeyCode::Esc, KeyCode::F(3), KeyCode::Char('q'), KeyCode::Char('й')] {
            assert!(viewer(b"x", 10, 3).handle_key(key(code)));
        }
        let mut v = viewer(b"x", 10, 3);
        v.handle_key(key(KeyCode::Char('/')));
        assert!(!v.handle_key(key(KeyCode::Char('q'))), "typed, not obeyed");
        v.paste("ab\ncd");
        assert_eq!(v.search_input.as_deref(), Some("qab"));
        assert!(!v.handle_key(key(KeyCode::Esc)), "closes the line only");
        assert!(v.search_input.is_none());
    }

    #[test]
    fn closing_the_viewer_cancels_the_read() {
        let (v, cancel) = FileViewer::new(Side::Left, "l".into(), "/f".into(), 1);
        let copy = v.clone();
        drop(v);
        assert!(!cancel.is_cancelled());
        drop(copy);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn debug_output_has_no_content() {
        let v = viewer(b"secret-token", 10, 3);
        assert!(!format!("{v:?}").contains("secret-token"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_regular_files_are_read_and_the_size_is_not_trusted() {
        let ft = filar_transport::LocalFileTransfer::new();
        let dir = std::env::temp_dir().join(format!("filar-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        std::fs::write(p("f"), "0123456789").unwrap();
        std::os::unix::fs::symlink(p("f"), p("link")).unwrap();
        std::os::unix::fs::symlink(p("gone"), p("broken")).unwrap();
        // A socket stands for every special file: no helper binary needed.
        let _socket = std::os::unix::net::UnixListener::bind(p("sock")).unwrap();
        let none = |_: u64, _: u64| {};
        let read = |path: String, limit| {
            let ft = &ft;
            let none = &none;
            async move { read_limited(ft, &path, limit, none).await }
        };
        assert_eq!(read(p("f"), 10).await.unwrap(), (b"0123456789".to_vec(), 10, false));
        assert_eq!(read(p("link"), 4).await.unwrap(), (b"0123".to_vec(), 10, true));
        assert!(read(p("broken"), 4).await.unwrap_err().contains("link is broken"));
        assert!(read(p(""), 4).await.unwrap_err().contains("folder"));
        assert!(read(p("sock"), 4).await.unwrap_err().contains("not a regular file"));
        #[cfg(target_os = "linux")]
        {
            let (bytes, size, _) = read("/proc/self/status".into(), 1 << 20).await.unwrap();
            assert!(size == 0 && !bytes.is_empty());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
