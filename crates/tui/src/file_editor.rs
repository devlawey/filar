//! File editor of the file panels (`F4` in Ctrl+G, #825): edits one local or
//! remote text file and saves it after an explicit confirmation.
//!
//! This module is the text buffer and the key handling. The runner reads the
//! file and writes it back through `filar_transport::replace_content`. The text
//! lives only in memory: it is never written to a local temporary file,
//! logged, exported or sent to the model, so every `Debug` leaves it out.

use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use filar_transport::{ReplaceError, ReplaceOutcome};
use tokio_util::sync::{CancellationToken, DropGuard};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::file_viewer::{display_line, find_text};

/// Largest file that can be edited, and the largest it can become.
pub const EDIT_LIMIT: usize = 1024 * 1024;

const TAB_STOP: usize = 8;
const WHEEL: isize = 3;
/// Undo steps kept.
const MAX_UNDO: usize = 10_000;
/// Changed lines counted before the count is given up.
const MAX_DIFF: usize = 1000;

/// Content of a file; its `Debug` shows only the size.
#[derive(Clone, PartialEq, Eq)]
pub struct FileBytes(pub Arc<[u8]>);

impl std::fmt::Debug for FileBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

/// Why `bytes` cannot be edited, if they cannot: saving must never damage
/// what the editor does not understand.
pub fn check_editable(bytes: &[u8], truncated: bool) -> Result<(), String> {
    if truncated {
        return Err(format!(
            "it is larger than {} — F3 views it",
            crate::file_panels::human_size(EDIT_LIMIT as u64)
        ));
    }
    if bytes.contains(&0) {
        return Err("it is a binary file — F3 views it".into());
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err("it is not UTF-8 text, saving would damage it — F3 views it".into());
    }
    Ok(())
}

/// One change of the text.
#[derive(Clone)]
struct Edit {
    at: usize,
    removed: String,
    inserted: String,
    cursor_before: usize,
}

/// The text with a cursor and an undo history. The text is the file byte for
/// byte (without a byte-order mark), line ends included: what is not edited
/// is saved as it was.
#[derive(Clone)]
pub struct Buffer {
    text: String,
    bom: bool,
    /// Byte offset each line starts at; a final line end starts an empty line.
    starts: Vec<usize>,
    /// Byte offset of the cursor, on a grapheme boundary.
    cursor: usize,
    /// Column kept while moving up and down.
    goal: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    /// The last edit was typing: the next character joins it.
    typing: bool,
    /// The console cannot draw everything (see `display_line`).
    legacy: bool,
}

/// Printable ASCII only: a byte is a column.
fn is_plain(line: &str) -> bool {
    line.bytes().all(|b| (0x20..0x7f).contains(&b))
}

impl Buffer {
    /// A buffer over valid UTF-8 `bytes`.
    pub fn new(bytes: &[u8], legacy: bool) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "it is not UTF-8 text".to_string())?;
        let bom = text.starts_with('\u{feff}');
        let text = text.strip_prefix('\u{feff}').unwrap_or(text).to_string();
        let mut b = Self {
            text,
            bom,
            starts: vec![0],
            cursor: 0,
            goal: None,
            undo: Vec::new(),
            redo: Vec::new(),
            typing: false,
            legacy,
        };
        b.index_from(0);
        Ok(b)
    }

    /// The file to save.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.text.len() + 3);
        if self.bom {
            out.extend_from_slice("\u{feff}".as_bytes());
        }
        out.extend_from_slice(self.text.as_bytes());
        out
    }

    /// Whether the text differs from the file content `bytes`.
    pub fn differs(&self, bytes: &[u8]) -> bool {
        let head = if self.bom { 3 } else { 0 };
        bytes.get(head..) != Some(self.text.as_bytes())
    }

    /// Size of the file as it would be saved.
    pub fn size(&self) -> usize {
        self.text.len() + if self.bom { 3 } else { 0 }
    }

    /// Whether the file starts with a byte-order mark.
    pub fn has_bom(&self) -> bool {
        self.bom
    }

    /// Recompute line starts after line `line`, which starts where it did.
    fn index_from(&mut self, line: usize) {
        self.starts.truncate(line + 1);
        let from = self.starts[line];
        self.starts.extend(
            self.text[from..]
                .bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| from + i + 1),
        );
    }

    /// Number of lines (at least one).
    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    fn line_at(&self, offset: usize) -> usize {
        self.starts.partition_point(|s| *s <= offset) - 1
    }

    /// Bytes of line `i` with its line end.
    fn full_range(&self, i: usize) -> Range<usize> {
        self.starts[i]..self.starts.get(i + 1).copied().unwrap_or(self.text.len())
    }

    /// Bytes of line `i` without its line end.
    fn range(&self, i: usize) -> Range<usize> {
        let r = self.full_range(i);
        r.start..r.start + strip_eol(&self.text[r.clone()]).len()
    }

    /// Text of line `i` without its line end.
    pub fn line(&self, i: usize) -> &str {
        self.text.get(self.range(i)).unwrap_or("")
    }

    /// Whether any line ends with CRLF, and whether any ends with a bare LF.
    pub fn line_ends(&self) -> (bool, bool) {
        let all = self.starts.len() - 1;
        let crlf = self.text.matches("\r\n").count();
        (crlf > 0, all > crlf)
    }

    /// Cursor as 0-based line and display column.
    pub fn position(&self) -> (usize, usize) {
        let line = self.line_at(self.cursor);
        (line, self.column(line, self.cursor))
    }

    /// Walk over the characters of `line`: offset, column, what is drawn.
    fn walk(&self, line: &str, mut f: impl FnMut(usize, usize, &str) -> ControlFlow<()>) {
        let mut col = 0;
        for (o, g) in line.grapheme_indices(true) {
            let shown: std::borrow::Cow<'_, str> = if g == "\t" {
                " ".repeat(TAB_STOP - col % TAB_STOP).into()
            } else {
                display_line(g, self.legacy).into()
            };
            if f(o, col, &shown).is_break() {
                return;
            }
            col += shown.width();
        }
    }

    /// Display column of byte `offset` in line `i`.
    fn column(&self, i: usize, offset: usize) -> usize {
        let r = self.range(i);
        let rel = offset.saturating_sub(r.start);
        let line = &self.text[r];
        let head = line.get(..rel).unwrap_or(line);
        if is_plain(head) {
            return rel;
        }
        let mut col = 0;
        self.walk(head, |_, c, shown| {
            col = c + shown.width();
            ControlFlow::Continue(())
        });
        col
    }

    /// Byte offset in line `i` of the character at display column `col`.
    fn offset_at(&self, i: usize, col: usize) -> usize {
        let r = self.range(i);
        let line = &self.text[r.clone()];
        if is_plain(line) {
            return r.start + col.min(line.len());
        }
        let mut at = line.len();
        self.walk(line, |o, c, shown| {
            if col < c + shown.width() {
                at = o;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        r.start + at
    }

    /// Line `i` as drawn, up to column `to`, with the drawn part of `hit`.
    pub fn display(&self, i: usize, to: usize, hit: Option<&Range<usize>>) -> (String, Option<Range<usize>>) {
        let r = self.range(i);
        let line = &self.text[r.clone()];
        let local = hit
            .filter(|h| h.start < r.end && h.end > r.start)
            .map(|h| h.start.saturating_sub(r.start)..(h.end - r.start).min(line.len()));
        if is_plain(line) {
            let end = line.len().min(to);
            return (
                line[..end].to_string(),
                local.map(|h| h.start.min(end)..h.end.min(end)),
            );
        }
        let mut out = String::new();
        let mut marked: Option<Range<usize>> = None;
        self.walk(line, |o, c, shown| {
            if c >= to {
                return ControlFlow::Break(());
            }
            let from = out.len();
            out.push_str(shown);
            if local.as_ref().is_some_and(|h| h.contains(&o)) {
                let start = marked.as_ref().map_or(from, |m| m.start);
                marked = Some(start..out.len());
            }
            ControlFlow::Continue(())
        });
        (out, marked)
    }

    fn set_cursor(&mut self, at: usize) {
        let mut at = at.min(self.text.len());
        // Never between the two halves of a CRLF.
        if self.text[..at].ends_with('\r') && self.text[at..].starts_with('\n') {
            at -= 1;
        }
        self.cursor = at;
    }

    fn splice(&mut self, at: usize, remove: usize, insert: &str) {
        // A removed line start can only be after `at`; a CR right before it
        // does not move one either.
        let line = self.line_at(at);
        self.text.replace_range(at..at + remove, insert);
        self.index_from(line);
    }

    /// Replace `remove` bytes at `at` with `insert`, as one undo step (or as
    /// part of the last one while typing).
    fn edit(&mut self, at: usize, remove: usize, insert: &str, typing: bool) {
        let before = self.cursor;
        let joined = typing
            && self.typing
            && remove == 0
            && self.undo.last_mut().is_some_and(|e| {
                let adjacent = e.at + e.inserted.len() == at;
                if adjacent {
                    e.inserted.push_str(insert);
                }
                adjacent
            });
        if !joined {
            if self.undo.len() >= MAX_UNDO {
                self.undo.remove(0);
            }
            self.undo.push(Edit {
                at,
                removed: self.text[at..at + remove].to_string(),
                inserted: insert.to_string(),
                cursor_before: before,
            });
        }
        self.redo.clear();
        // A space ends the step, so undo goes word by word.
        self.typing = typing && !insert.ends_with(char::is_whitespace);
        self.goal = None;
        self.splice(at, remove, insert);
        self.set_cursor(at + insert.len());
    }

    /// The line end `Enter` inserts: that of the line, or of the one before.
    fn eol(&self) -> &'static str {
        let line = self.line_at(self.cursor);
        for i in [Some(line), line.checked_sub(1)].into_iter().flatten() {
            let text = &self.text[self.full_range(i)];
            if text.ends_with("\r\n") {
                return "\r\n";
            }
            if text.ends_with('\n') {
                return "\n";
            }
        }
        "\n"
    }

    /// `text` as it goes into the file: control characters dropped, line ends
    /// those of the file.
    fn prepare(&self, text: &str) -> String {
        let text: String = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        if text.contains('\n') {
            text.replace('\n', self.eol())
        } else {
            text
        }
    }

    /// `range` widened to whole characters: a search may match only the
    /// accent of a letter, and the cursor must not stand between the two.
    fn whole(&self, range: Range<usize>) -> Range<usize> {
        let line = self.range(self.line_at(range.start));
        let mut out = range.clone();
        for (o, g) in self.text[line.clone()].grapheme_indices(true) {
            let (from, to) = (line.start + o, line.start + o + g.len());
            if from >= range.end {
                break;
            }
            if from <= range.start && range.start < to {
                out.start = from;
            }
            out.end = out.end.max(to);
        }
        out
    }

    /// Start of the character before the cursor (a line end counts as one).
    fn before(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    /// End of the character after the cursor.
    fn after(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |g| self.cursor + g.len())
    }

    fn backspace(&mut self) {
        let from = self.before();
        if from < self.cursor {
            self.edit(from, self.cursor - from, "", false);
        }
    }

    fn delete(&mut self) {
        let to = self.after();
        if to > self.cursor {
            self.edit(self.cursor, to - self.cursor, "", false);
        }
    }

    fn undo(&mut self) -> bool {
        let Some(e) = self.undo.pop() else {
            return false;
        };
        self.splice(e.at, e.inserted.len(), &e.removed);
        self.set_cursor(e.cursor_before);
        self.redo.push(e);
        self.typing = false;
        self.goal = None;
        true
    }

    fn redo(&mut self) -> bool {
        let Some(e) = self.redo.pop() else {
            return false;
        };
        self.splice(e.at, e.removed.len(), &e.inserted);
        self.set_cursor(e.at + e.inserted.len());
        self.undo.push(e);
        self.typing = false;
        self.goal = None;
        true
    }

    /// Move the cursor to byte `at`.
    fn go(&mut self, at: usize) {
        self.set_cursor(at);
        self.goal = None;
        self.typing = false;
    }

    fn vertical(&mut self, delta: isize) {
        let (line, col) = self.position();
        let goal = self.goal.unwrap_or(col);
        let to = line.saturating_add_signed(delta).min(self.line_count() - 1);
        let at = self.offset_at(to, goal);
        self.go(at);
        self.goal = Some(goal);
    }
}

/// `line` without its line end.
fn strip_eol(line: &str) -> &str {
    match line.strip_suffix('\n') {
        Some(l) => l.strip_suffix('\r').unwrap_or(l),
        None => line,
    }
}

/// Lines added and removed between two texts; `None` when there are more than
/// [`MAX_DIFF`] of them (Myers' algorithm, lengths only).
fn line_changes(old: &str, new: &str) -> Option<(usize, usize)> {
    let a: Vec<&str> = old.split_inclusive('\n').collect();
    let b: Vec<&str> = new.split_inclusive('\n').collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[head..], &b[head..]);
    let tail = a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[..a.len() - tail], &b[..b.len() - tail]);
    let (n, m) = (a.len() as isize, b.len() as isize);
    if (n - m).unsigned_abs() > MAX_DIFF {
        return None;
    }
    let mid = MAX_DIFF as isize + 1;
    // `reach[k]`: how far into `a` the best path on diagonal `k` got.
    let mut reach = vec![0isize; 2 * MAX_DIFF + 3];
    for d in 0..=MAX_DIFF as isize {
        for k in (-d..=d).step_by(2) {
            let at = (mid + k) as usize;
            let mut x = if k == -d || (k != d && reach[at - 1] < reach[at + 1]) {
                reach[at + 1]
            } else {
                reach[at - 1] + 1
            };
            while x < n && x - k < m && a[x as usize] == b[(x - k) as usize] {
                x += 1;
            }
            reach[at] = x;
            if k == n - m && x >= n {
                return Some((((d + m - n) / 2) as usize, ((d + n - m) / 2) as usize));
            }
        }
    }
    None
}

/// A question over the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorDialog {
    /// Save? `closing`: asked on the way out, `n` throws the changes away.
    Save {
        /// Lines added and removed, when they can be counted.
        changes: Option<(usize, usize)>,
        /// Leave the editor afterwards.
        closing: bool,
    },
    /// Somebody else changed the file meanwhile: overwrite?
    Changed,
    /// The new file cannot keep this of the old one: save anyway?
    Loss(Vec<String>),
}

/// What the runner writes. Every one comes from an explicit answer of the user.
#[derive(Debug, Clone)]
pub struct SaveJob {
    /// The content when it was read or last saved.
    pub original: FileBytes,
    /// The content to write.
    pub content: FileBytes,
    /// The host the file was read from, the only one to write to.
    pub host: String,
    /// The user agreed to overwrite somebody else's change.
    pub allow_changed: bool,
    /// The user agreed to lose the owner, permissions or hard links.
    pub allow_metadata_loss: bool,
    /// Cancelled by `Esc`, or when the editor goes away.
    pub cancel: CancellationToken,
}

/// What a key asks for beyond the editor's own state.
#[derive(Debug, Clone)]
pub enum EditorAction {
    /// Nothing.
    None,
    /// Close the editor.
    Close,
    /// Write the file.
    Save(SaveJob),
}

/// Result of a save, for the panels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveResult {
    /// Not saved, or waiting for an answer.
    Open,
    /// Saved: a line for the feed, and whether the editor closes.
    Saved {
        /// What was saved where; no content.
        feed: String,
        /// Close the editor.
        close: bool,
    },
}

/// Where the editor stands.
#[derive(Clone)]
pub enum EditorState {
    /// Reading the file.
    Loading,
    /// It cannot be edited.
    Failed(String),
    /// Open for editing.
    Open(Box<Buffer>),
}

/// The editor of one file.
#[derive(Clone)]
pub struct FileEditor {
    /// Host label.
    pub label: String,
    /// Full path.
    pub path: String,
    /// The host is tagged `prod`.
    pub prod: bool,
    /// Which host the text came from (see `PanelConn::identity` in the
    /// runner): it is saved only there.
    host: String,
    /// The whole question was on screen at the last draw: it may be answered.
    pub dialog_fits: bool,
    /// Number of the editor; answers for another one are dropped.
    pub generation: u64,
    /// State.
    pub state: EditorState,
    /// Open question.
    pub dialog: Option<EditorDialog>,
    /// A save is running.
    pub saving: Option<Arc<DropGuard>>,
    /// Message in the bottom line; `true` for a problem.
    pub message: Option<(String, bool)>,
    /// Search text being typed.
    pub search_input: Option<String>,
    /// First line drawn.
    pub top: usize,
    /// First column drawn.
    pub left: usize,
    hit: Option<Range<usize>>,
    query: String,
    original: FileBytes,
    /// Line to start on (0-based).
    start_line: usize,
    closing: bool,
    allow_changed: bool,
    allow_metadata_loss: bool,
    view: (usize, usize),
    _cancel: Arc<DropGuard>,
}

impl std::fmt::Debug for FileEditor {
    /// Never prints the text.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileEditor")
            .field("label", &self.label)
            .field("path", &self.path)
            .field("generation", &self.generation)
            .field("dialog", &self.dialog)
            .field("saving", &self.saving.is_some())
            .finish_non_exhaustive()
    }
}

impl FileEditor {
    /// An editor waiting for the file. The token is cancelled when it closes.
    pub fn new(
        label: String,
        path: String,
        prod: bool,
        start_line: usize,
        generation: u64,
    ) -> (Self, CancellationToken) {
        let cancel = CancellationToken::new();
        let editor = Self {
            label,
            path,
            prod,
            host: String::new(),
            dialog_fits: true,
            generation,
            state: EditorState::Loading,
            dialog: None,
            saving: None,
            message: None,
            search_input: None,
            top: 0,
            left: 0,
            hit: None,
            query: String::new(),
            original: FileBytes(Arc::from(Vec::new())),
            start_line,
            closing: false,
            allow_changed: false,
            allow_metadata_loss: false,
            view: (80, 20),
            _cancel: Arc::new(cancel.clone().drop_guard()),
        };
        (editor, cancel)
    }

    /// The file was read from `host`.
    pub fn loaded(&mut self, host: String, result: Result<FileBytes, String>, legacy: bool) {
        self.host = host;
        self.state = match result.and_then(|b| Buffer::new(&b.0, legacy).map(|t| (b, t))) {
            Ok((bytes, mut buffer)) => {
                let line = self.start_line.min(buffer.line_count() - 1);
                buffer.go(buffer.starts[line]);
                self.top = line;
                self.original = bytes;
                EditorState::Open(Box::new(buffer))
            }
            Err(e) => EditorState::Failed(e),
        };
    }

    /// The text, once read.
    pub fn buffer(&self) -> Option<&Buffer> {
        match &self.state {
            EditorState::Open(b) => Some(b),
            _ => None,
        }
    }

    /// Whether there is something to save.
    pub fn modified(&self) -> bool {
        self.buffer().is_some_and(|b| b.differs(&self.original.0))
    }

    /// The connection to the host came back, or did not.
    pub fn connection(&mut self, result: Result<(), &str>) {
        let message = match (&self.state, result) {
            (EditorState::Open(_), Ok(())) => "Connected again: F2 saves".to_string(),
            (EditorState::Open(_), Err(e)) => format!("No connection, F2 tries again: {e}"),
            (_, Ok(())) => "Connected again: Esc, then F4 opens the file".to_string(),
            (_, Err(e)) => format!("No connection, Esc, then r tries again: {e}"),
        };
        self.message = Some((message, result.is_err()));
    }

    /// Current search match.
    pub fn hit(&self) -> Option<&Range<usize>> {
        self.hit.as_ref()
    }

    /// `host:/path`.
    pub fn place(&self) -> String {
        format!("{}:{}", self.label, self.path)
    }

    /// Fit to a text area of `width` x `height` and keep the cursor in it.
    /// Returns the cursor's place there.
    pub fn set_view(&mut self, width: usize, height: usize) -> Option<(usize, usize)> {
        self.view = (width.max(1), height.max(1));
        let (line, col) = self.buffer()?.position();
        let (width, height) = self.view;
        if line < self.top {
            self.top = line;
        } else if line >= self.top + height {
            self.top = line + 1 - height;
        }
        // The last column is for the "goes on" mark.
        let room = width.saturating_sub(1).max(1);
        if col < self.left {
            self.left = col.saturating_sub(room / 4);
        } else if col >= self.left + room {
            self.left = col + 1 - room + room / 4;
        }
        Some((col - self.left, line - self.top))
    }

    /// Wheel over the editor.
    pub fn wheel(&mut self, up: bool) {
        if self.dialog.is_some() || self.saving.is_some() {
            return;
        }
        if let EditorState::Open(b) = &mut self.state {
            b.vertical(if up { -WHEEL } else { WHEEL });
        }
    }

    /// Pasted text, as one undo step.
    pub fn paste(&mut self, text: &str) {
        if let Some(input) = self.search_input.as_mut() {
            input.extend(text.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()));
        } else if self.dialog.is_none() && self.saving.is_none() {
            self.insert(text, false);
        }
    }

    fn insert(&mut self, text: &str, typing: bool) {
        let EditorState::Open(b) = &mut self.state else {
            return;
        };
        let text = b.prepare(text);
        if text.is_empty() {
            return;
        }
        if b.size() + text.len() > EDIT_LIMIT {
            self.message = Some((
                format!(
                    "Too much: a file over {} cannot be edited",
                    crate::file_panels::human_size(EDIT_LIMIT as u64)
                ),
                true,
            ));
            return;
        }
        b.edit(b.cursor, 0, &text, typing);
        self.hit = None;
    }

    /// Ask whether to save (or say there is nothing to).
    fn ask_save(&mut self, closing: bool) -> EditorAction {
        if !self.modified() {
            if closing {
                return EditorAction::Close;
            }
            self.message = Some(("No changes to save".into(), false));
            return EditorAction::None;
        }
        let changes = self.buffer().and_then(|b| {
            let old = std::str::from_utf8(&self.original.0).ok()?;
            line_changes(old.strip_prefix('\u{feff}').unwrap_or(old), &b.text)
        });
        self.dialog = Some(EditorDialog::Save { changes, closing });
        EditorAction::None
    }

    fn save(&mut self) -> EditorAction {
        let Some(content) = self.buffer().map(Buffer::to_bytes) else {
            return EditorAction::None;
        };
        let cancel = CancellationToken::new();
        self.saving = Some(Arc::new(cancel.clone().drop_guard()));
        self.message = None;
        EditorAction::Save(SaveJob {
            original: self.original.clone(),
            content: FileBytes(content.into()),
            host: self.host.clone(),
            allow_changed: self.allow_changed,
            allow_metadata_loss: self.allow_metadata_loss,
            cancel,
        })
    }

    /// The runner's answer to a save.
    pub fn saved(&mut self, result: Result<ReplaceOutcome, ReplaceError>) -> SaveResult {
        if self.saving.take().is_none() {
            return SaveResult::Open;
        }
        match result {
            Ok(ReplaceOutcome::Replaced { leftovers, .. }) => {
                if let Some(bytes) = self.buffer().map(Buffer::to_bytes) {
                    self.original = FileBytes(bytes.into());
                }
                let size = match self.original.0.len() {
                    n if n < 1024 => format!("{n} bytes"),
                    n => crate::file_panels::human_size(n as u64),
                };
                let mut feed = format!("File edited: {} ({size})", self.place());
                let mut note = format!("Saved, {size}");
                if !leftovers.is_empty() {
                    let left = format!(". Left behind, remove by hand: {}", leftovers.join(", "));
                    feed.push_str(&left);
                    note.push_str(&left);
                }
                self.message = Some((note, !leftovers.is_empty()));
                SaveResult::Saved {
                    feed,
                    close: self.closing,
                }
            }
            Ok(ReplaceOutcome::Changed) => {
                self.dialog = Some(EditorDialog::Changed);
                SaveResult::Open
            }
            Ok(ReplaceOutcome::WouldLose(loss)) => {
                self.dialog = Some(EditorDialog::Loss(loss.describe()));
                SaveResult::Open
            }
            Err(e) => {
                self.message = Some((format!("Not saved: {e}"), true));
                SaveResult::Open
            }
        }
    }

    /// Keys of an open question.
    fn dialog_key(&mut self, dialog: EditorDialog, key: KeyEvent) -> EditorAction {
        // What is being agreed to must have been readable.
        if !self.dialog_fits && key.code != KeyCode::Esc {
            self.dialog = Some(dialog);
            return EditorAction::None;
        }
        let yes = matches!(key.code, KeyCode::Char('y' | 'Y' | 'н' | 'Н'));
        match &dialog {
            EditorDialog::Save { closing, .. } => {
                if yes || key.code == KeyCode::Enter {
                    self.closing = *closing;
                    self.allow_changed = false;
                    self.allow_metadata_loss = false;
                    return self.save();
                }
                if matches!(key.code, KeyCode::Char('n' | 'N' | 'т' | 'Т')) {
                    return if *closing {
                        EditorAction::Close
                    } else {
                        EditorAction::None
                    };
                }
            }
            // No Enter here: a reflex must not overwrite somebody's work.
            EditorDialog::Changed => {
                if matches!(key.code, KeyCode::Char('o' | 'O' | 'щ' | 'Щ')) {
                    self.allow_changed = true;
                    return self.save();
                }
            }
            EditorDialog::Loss(_) => {
                if yes {
                    self.allow_metadata_loss = true;
                    return self.save();
                }
            }
        }
        if key.code != KeyCode::Esc {
            self.dialog = Some(dialog);
        }
        EditorAction::None
    }

    /// Handle a key.
    pub fn handle_key(&mut self, key: KeyEvent) -> EditorAction {
        if self.saving.is_some() {
            // Dropping the guard stops the write; its answer is waited for.
            if key.code == KeyCode::Esc {
                if let Some(guard) = self.saving.as_ref() {
                    guard.token().cancel();
                }
                self.message = Some(("Cancelling…".into(), false));
            }
            return EditorAction::None;
        }
        if let Some(dialog) = self.dialog.take() {
            return self.dialog_key(dialog, key);
        }
        if self.search_input.is_some() {
            self.search_key(key);
            return EditorAction::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // AltGr arrives as Ctrl+Alt with the character it types.
        let chord = ctrl != alt;
        let leave = match key.code {
            KeyCode::Esc | KeyCode::F(4) => true,
            // Leaving the tab or filar starts with leaving the file.
            KeyCode::Char('q' | 'Q' | 'й' | 'Й' | 'w' | 'W' | 'ц' | 'Ц') => ctrl && !alt,
            _ => false,
        };
        if leave {
            return self.ask_save(true);
        }
        let page = self.view.1.saturating_sub(1).max(1) as isize;
        self.message = None;
        let EditorState::Open(b) = &mut self.state else {
            return EditorAction::None;
        };
        match key.code {
            KeyCode::F(2) => return self.ask_save(false),
            KeyCode::F(7) => self.search_input = Some(String::new()),
            KeyCode::Char(c) if chord => match c {
                _ if alt => {}
                's' | 'S' | 'ы' | 'Ы' => return self.ask_save(false),
                'f' | 'F' | 'а' | 'А' => self.search_input = Some(String::new()),
                'z' | 'Z' | 'я' | 'Я' => {
                    if !b.undo() {
                        self.message = Some(("Nothing to undo".into(), false));
                    }
                    self.hit = None;
                }
                'y' | 'Y' | 'н' | 'Н' => {
                    if !b.redo() {
                        self.message = Some(("Nothing to redo".into(), false));
                    }
                    self.hit = None;
                }
                _ => {}
            },
            KeyCode::Char(c) => self.insert(c.encode_utf8(&mut [0; 4]), true),
            KeyCode::Enter => self.insert("\n", false),
            KeyCode::Tab => self.insert("\t", true),
            KeyCode::Backspace => {
                b.backspace();
                self.hit = None;
            }
            KeyCode::Delete => {
                b.delete();
                self.hit = None;
            }
            KeyCode::Left => b.go(b.before()),
            KeyCode::Right => b.go(b.after()),
            KeyCode::Up => b.vertical(-1),
            KeyCode::Down => b.vertical(1),
            KeyCode::PageUp => b.vertical(-page),
            KeyCode::PageDown => b.vertical(page),
            KeyCode::Home if ctrl => b.go(0),
            KeyCode::End if ctrl => b.go(b.text.len()),
            KeyCode::Home => b.go(b.range(b.line_at(b.cursor)).start),
            KeyCode::End => b.go(b.range(b.line_at(b.cursor)).end),
            _ => {}
        }
        EditorAction::None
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
                }
                self.find_next();
            }
            KeyCode::Char(c)
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    == key.modifiers.contains(KeyModifiers::ALT) =>
            {
                input.push(c)
            }
            _ => {}
        }
    }

    /// Next match after the cursor, around the end of the file.
    fn find_next(&mut self) {
        if self.query.is_empty() {
            return;
        }
        let EditorState::Open(b) = &mut self.state else {
            return;
        };
        // Standing on the last match: go past it.
        let from = match &self.hit {
            Some(h) if h.start == b.cursor => b.after(),
            _ => b.cursor,
        };
        let ahead = find_text(&b.text, &self.query, from..b.text.len()).next();
        let around = ahead.is_none();
        match ahead.or_else(|| find_text(&b.text, &self.query, 0..from).next()) {
            Some(hit) => {
                let hit = b.whole(hit);
                b.go(hit.start);
                self.hit = Some(hit);
                self.message = around.then(|| ("Search continued from the top".into(), false));
            }
            None => {
                self.hit = None;
                self.message = Some((format!("Not found: {}", self.query), true));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filar_transport::MetadataLoss;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn editor(text: &str) -> FileEditor {
        let (mut e, _) = FileEditor::new("web1".into(), "/etc/app.conf".into(), false, 0, 1);
        e.loaded("root@web1:22".into(), Ok(FileBytes(text.as_bytes().into())), false);
        e.set_view(40, 10);
        e
    }

    fn press(e: &mut FileEditor, codes: &[KeyCode]) {
        for c in codes {
            e.handle_key(key(*c));
        }
    }

    fn typed(e: &mut FileEditor, s: &str) {
        for c in s.chars() {
            e.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn text(e: &FileEditor) -> String {
        String::from_utf8(e.buffer().expect("open").to_bytes()).expect("utf-8")
    }

    fn save(e: &mut FileEditor) -> SaveJob {
        e.handle_key(key(KeyCode::F(2)));
        match e.handle_key(key(KeyCode::Char('y'))) {
            EditorAction::Save(job) => job,
            other => panic!("no save: {other:?}"),
        }
    }

    fn done() -> Result<ReplaceOutcome, ReplaceError> {
        Ok(ReplaceOutcome::Replaced {
            path: "/etc/app.conf".into(),
            leftovers: vec![],
        })
    }

    #[test]
    fn what_is_not_edited_is_saved_byte_for_byte() {
        for original in [
            "a\r\nb\r\nc\r\n",
            "a\nb\r\nc",
            "\u{feff}a\r\nb",
            "a\n\n\tb \x1b[0m\x0c\n",
            "one\rtwo\nthree",
            "b",
        ] {
            let mut e = editor(original);
            assert!(!e.modified());
            press(&mut e, &[KeyCode::End]);
            typed(&mut e, "X");
            let changed = text(&e);
            assert!(e.modified());
            assert_eq!(changed.replacen('X', "", 1), original);
            press(&mut e, &[KeyCode::Backspace]);
            assert_eq!(text(&e), original);
            assert!(!e.modified(), "back to the original is no change");
        }
    }

    #[test]
    fn enter_and_paste_use_the_line_ends_of_the_file() {
        let mut e = editor("a\r\nb");
        press(&mut e, &[KeyCode::End, KeyCode::Enter]);
        typed(&mut e, "x");
        assert_eq!(text(&e), "a\r\nx\r\nb");
        press(&mut e, &[KeyCode::Down, KeyCode::End]);
        e.paste("1\n2\r\n3\r4\u{1b}");
        assert_eq!(text(&e), "a\r\nx\r\nb1\r\n2\r\n3\r\n4");
        e.handle_key(ctrl('z'));
        assert_eq!(text(&e), "a\r\nx\r\nb", "a paste is undone at once");
    }

    #[test]
    fn characters_are_moved_over_and_removed_whole() {
        // A combining accent, a family emoji, a CRLF.
        let mut e = editor("e\u{301}👨‍👩‍👧я\r\nz");
        press(&mut e, &[KeyCode::Right]);
        assert_eq!(e.buffer().unwrap().cursor, 3);
        press(&mut e, &[KeyCode::Delete]);
        assert_eq!(text(&e), "e\u{301}я\r\nz");
        press(&mut e, &[KeyCode::Right, KeyCode::Right]);
        assert_eq!(e.buffer().unwrap().position(), (1, 0));
        press(&mut e, &[KeyCode::Backspace]);
        assert_eq!(text(&e), "e\u{301}яz", "a CRLF goes as one");
        press(&mut e, &[KeyCode::Backspace, KeyCode::Backspace, KeyCode::Backspace]);
        assert_eq!(text(&e), "z");
    }

    #[test]
    fn undo_goes_by_words_and_redo_returns() {
        let mut e = editor("");
        typed(&mut e, "ab cd");
        e.handle_key(ctrl('z'));
        assert_eq!(text(&e), "ab ");
        e.handle_key(ctrl('я'));
        assert_eq!(text(&e), "");
        e.handle_key(ctrl('z'));
        assert_eq!(e.message.as_ref().unwrap().0, "Nothing to undo");
        e.handle_key(ctrl('y'));
        e.handle_key(ctrl('н'));
        assert_eq!(text(&e), "ab cd");
        e.handle_key(ctrl('z'));
        typed(&mut e, "X");
        e.handle_key(ctrl('y'));
        assert_eq!(text(&e), "ab X", "a new edit drops the redo");
    }

    #[test]
    fn moving_up_and_down_keeps_the_column() {
        let mut e = editor("длинная строка\nк\n\tтаб и текст\n");
        press(&mut e, &[KeyCode::End, KeyCode::Down]);
        assert_eq!(e.buffer().unwrap().position(), (1, 1));
        press(&mut e, &[KeyCode::Down]);
        assert_eq!(e.buffer().unwrap().position(), (2, 14));
        press(&mut e, &[KeyCode::PageDown]);
        assert_eq!(e.buffer().unwrap().position(), (3, 0), "the empty last line");
        e.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
        assert_eq!(e.buffer().unwrap().position(), (0, 0));
        e.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert_eq!(e.buffer().unwrap().position().0, 3);
    }

    #[test]
    fn the_view_follows_the_cursor() {
        let mut e = editor(&format!("{}\n{}", "x".repeat(100), "l\n".repeat(50)));
        press(&mut e, &[KeyCode::End]);
        let (x, y) = e.set_view(40, 10).unwrap();
        assert!(x < 39 && y == 0 && e.left > 60);
        e.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        assert_eq!(e.set_view(40, 10), Some((0, 9)));
        assert_eq!(e.left, 0);
    }

    #[test]
    fn altgr_types_and_other_chords_do_not() {
        let mut e = editor("");
        e.handle_key(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        e.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        e.handle_key(ctrl('c'));
        assert_eq!(text(&e), "@");
    }

    #[test]
    fn nothing_is_saved_without_a_yes() {
        let mut e = editor("a\nb\n");
        e.handle_key(key(KeyCode::F(2)));
        assert!(e.dialog.is_none(), "nothing to save");
        typed(&mut e, "x");
        for open in [key(KeyCode::F(2)), ctrl('s'), ctrl('ы')] {
            assert!(matches!(e.handle_key(open), EditorAction::None));
            assert_eq!(
                e.dialog,
                Some(EditorDialog::Save {
                    changes: Some((1, 1)),
                    closing: false
                })
            );
            assert!(matches!(e.handle_key(key(KeyCode::Char('x'))), EditorAction::None));
            assert!(matches!(e.handle_key(key(KeyCode::Esc)), EditorAction::None));
            assert!(e.dialog.is_none() && e.saving.is_none());
        }
        assert_eq!(text(&e), "xa\nb\n", "keys of the question are not typed");
        let job = save(&mut e);
        assert_eq!((&*job.original.0, &*job.content.0), (&b"a\nb\n"[..], &b"xa\nb\n"[..]));
        assert!(!job.allow_changed && !job.allow_metadata_loss);
        assert_eq!(job.host, "root@web1:22");
        let r = e.saved(done());
        assert!(matches!(r, SaveResult::Saved { close: false, .. }));
        assert!(!e.modified());
    }

    #[test]
    fn leaving_with_changes_asks() {
        for leave in [key(KeyCode::Esc), key(KeyCode::F(4)), ctrl('q'), ctrl('ц')] {
            let mut e = editor("a");
            assert!(matches!(e.handle_key(leave), EditorAction::Close));
            typed(&mut e, "x");
            assert!(matches!(e.handle_key(leave), EditorAction::None));
            assert!(matches!(e.dialog, Some(EditorDialog::Save { closing: true, .. })));
            e.handle_key(key(KeyCode::Esc));
            assert_eq!(text(&e), "xa", "back to the text");
            e.handle_key(leave);
            assert!(matches!(e.handle_key(key(KeyCode::Char('т'))), EditorAction::Close));
            e.handle_key(leave);
            assert!(matches!(e.handle_key(key(KeyCode::Enter)), EditorAction::Save(_)));
            assert!(matches!(e.saved(done()), SaveResult::Saved { close: true, .. }));
        }
    }

    #[test]
    fn a_foreign_change_and_lost_metadata_are_asked_about() {
        let mut e = editor("a");
        typed(&mut e, "x");
        save(&mut e);
        assert_eq!(e.saved(Ok(ReplaceOutcome::Changed)), SaveResult::Open);
        assert!(matches!(e.handle_key(key(KeyCode::Enter)), EditorAction::None));
        let EditorAction::Save(job) = e.handle_key(key(KeyCode::Char('o'))) else {
            panic!("overwrite");
        };
        assert!(job.allow_changed && !job.allow_metadata_loss);
        let loss = MetadataLoss {
            mode: Some((0o640, 0o600)),
            ..Default::default()
        };
        e.saved(Ok(ReplaceOutcome::WouldLose(loss)));
        assert!(matches!(&e.dialog, Some(EditorDialog::Loss(l)) if l[0].contains("0640")));
        let EditorAction::Save(job) = e.handle_key(key(KeyCode::Char('y'))) else {
            panic!("save anyway");
        };
        assert!(job.allow_changed && job.allow_metadata_loss);
        e.saved(Ok(ReplaceOutcome::Changed));
        e.handle_key(key(KeyCode::Esc));
        assert!(e.modified() && text(&e) == "xa");
        // The next save starts without the permissions given before.
        let job = save(&mut e);
        assert!(!job.allow_changed && !job.allow_metadata_loss);
    }

    #[test]
    fn a_failed_or_cancelled_save_keeps_the_text() {
        let mut e = editor("a");
        typed(&mut e, "x");
        let job = save(&mut e);
        typed(&mut e, "ignored");
        e.handle_key(key(KeyCode::Esc));
        assert!(job.cancel.is_cancelled());
        let r = e.saved(Err(ReplaceError {
            error: "connection lost".into(),
            leftovers: vec!["/etc/app.conf.filar-part".into()],
            cancelled: false,
        }));
        assert_eq!(r, SaveResult::Open);
        let (m, problem) = e.message.clone().unwrap();
        assert!(problem && m.contains("connection lost") && m.contains("filar-part"), "{m}");
        assert!(e.modified() && text(&e) == "xa");
        save(&mut e);
    }

    #[test]
    fn closing_the_editor_stops_the_save() {
        let mut e = editor("a");
        typed(&mut e, "x");
        let job = save(&mut e);
        drop(e);
        assert!(job.cancel.is_cancelled());
    }

    #[test]
    fn what_cannot_be_edited_safely_is_refused() {
        assert!(check_editable("текст\r\n".as_bytes(), false).is_ok());
        assert!(check_editable(b"", false).is_ok());
        assert!(check_editable(b"a", true).unwrap_err().contains("larger than 1.0M"));
        assert!(check_editable(b"a\0b", false).unwrap_err().contains("binary"));
        assert!(check_editable(b"caf\xe9", false).unwrap_err().contains("not UTF-8"));
        let mut e = editor(&"x".repeat(EDIT_LIMIT - 1));
        typed(&mut e, "ab");
        assert_eq!(e.buffer().unwrap().size(), EDIT_LIMIT, "no growing past the limit");
        assert!(e.message.is_some());
        // Exactly up to the limit is fine, with the line ends as written.
        let mut e = editor(&format!("a\n{}", "x".repeat(EDIT_LIMIT - 3)));
        e.paste("\r\n");
        assert_eq!(e.buffer().unwrap().size(), EDIT_LIMIT);
        let mut e = editor(&format!("a\r\n{}", "x".repeat(EDIT_LIMIT - 4)));
        e.paste("\n");
        assert_eq!(e.buffer().unwrap().size(), EDIT_LIMIT - 1, "a CRLF would not fit");
    }

    #[test]
    fn a_question_that_does_not_fit_cannot_be_agreed_to() {
        let mut e = editor("a");
        typed(&mut e, "x");
        e.handle_key(key(KeyCode::F(2)));
        e.dialog_fits = false;
        for c in [KeyCode::Char('y'), KeyCode::Enter, KeyCode::Char('n')] {
            assert!(matches!(e.handle_key(key(c)), EditorAction::None));
            assert!(e.dialog.is_some());
        }
        e.handle_key(key(KeyCode::Esc));
        assert!(e.dialog.is_none());
    }

    #[test]
    fn search_finds_and_repeats() {
        let mut e = editor("Порт 80\nпорт 81\n");
        e.handle_key(ctrl('а'));
        typed(&mut e, "ПОРТ");
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.buffer().unwrap().position(), (0, 0));
        press(&mut e, &[KeyCode::F(7), KeyCode::Enter]);
        assert_eq!(e.buffer().unwrap().position(), (1, 0));
        press(&mut e, &[KeyCode::F(7), KeyCode::Enter]);
        assert_eq!(e.buffer().unwrap().position(), (0, 0));
        assert!(e.message.as_ref().unwrap().0.contains("from the top"));
        // An accent is found with the letter it sits on.
        let mut e = editor("xe\u{301}y");
        e.handle_key(ctrl('f'));
        typed(&mut e, "\u{301}");
        e.handle_key(key(KeyCode::Enter));
        assert_eq!(e.buffer().unwrap().cursor, 1);
        assert_eq!(e.hit(), Some(&(1..4)));
        press(&mut e, &[KeyCode::Delete]);
        assert_eq!(text(&e), "xy");
    }

    #[test]
    fn changed_lines_are_counted() {
        assert_eq!(line_changes("a\nb\nc\n", "a\nX\nc\n"), Some((1, 1)));
        assert_eq!(line_changes("a\nb\nc\nd\n", "0\na\nb\nd\nE\n"), Some((2, 1)));
        assert_eq!(line_changes("a\n", "a\r\n"), Some((1, 1)));
        assert_eq!(line_changes("", "a\nb"), Some((2, 0)));
        assert_eq!(line_changes("a", "a"), Some((0, 0)));
        let (a, b) = ("a\n".repeat(2000), "b\n".repeat(2000));
        assert_eq!(line_changes(&a, &b), None);
    }

    #[test]
    fn control_characters_are_drawn_as_stand_ins() {
        let e = editor("a\tb\x1b[1m\u{202e}c");
        let (shown, _) = e.buffer().unwrap().display(0, 80, None);
        assert_eq!(shown, "a       b^[[1m<U+202E>c");
        let (shown, hit) = e.buffer().unwrap().display(0, 80, Some(&(2..3)));
        assert_eq!(&shown[hit.unwrap()], "b");
    }

    #[test]
    fn debug_output_has_no_content() {
        let mut e = editor("secret-token");
        typed(&mut e, "x");
        let job = save(&mut e);
        assert!(!format!("{e:?} {job:?}").contains("secret-token"));
    }
}
