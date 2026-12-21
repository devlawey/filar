//! Cached chat layout for efficient rendering and mouse hit-testing.
//!
//! [`ChatLayoutCache`] stores pre-rendered lines so that `render_chat_history`
//! does not re-wrap text on every frame (up to 60 fps).  The cache is
//! invalidated when the terminal width changes, when messages are
//! added/removed, or when the last block's revision changes (for streaming
//! updates in task 7).
//!
//! Each [`RenderedLine`] carries a `block_index` back-pointer into
//! `app.messages` and a [`LineRegion`] tag, enabling future mouse
//! hit-testing ("which block was clicked?") without a separate scan.

use std::collections::{HashMap, HashSet};

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use filar_core::ChatBlock;

use super::text::{
    display_command, expand_tabs, render_markdown_line, sanitize_output, strip_emoji, wrap_text,
    MarkdownState,
};
use super::theme::Theme;
use crate::app::SafetyLevel;

/// Which part of a [`ChatBlock`] a rendered line belongs to.
///
/// Used for hit-testing precision: a click on a `Header` might select the
/// whole block, while a click on `Output` could toggle output collapsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRegion {
    /// Header line: `> You`, `* Agent`, `> Command [ok]`, etc.
    Header,
    /// Body text: wrapped content of a user / agent / error message.
    Body,
    /// Command output line (prefixed with `  | `).
    Output,
    /// The `... (N more lines)` truncation marker (future toggle target).
    OutputToggle,
    /// Empty spacer line between blocks.
    Spacer,
}

/// A single rendered line of chat, with metadata for hit-testing.
pub struct RenderedLine {
    /// The fully-styled line, ready for display.
    pub line: Line<'static>,
    /// Index into `app.messages`, or `None` for spacer lines.
    pub block_index: Option<usize>,
    /// Which region of the block this line represents.
    pub region: LineRegion,
}

/// Cached layout of the chat history.
///
/// The cache is rebuilt only when one of its invalidation keys changes
/// (width, message count, or message revision).  Between rebuilds,
/// `render_chat_history` simply slices `lines` by scroll offset — no
/// text wrapping or emoji stripping is repeated.
pub struct ChatLayoutCache {
    /// All rendered lines, in display order.
    pub lines: Vec<RenderedLine>,
    /// Width (inner, without borders) for which the cache was built.
    width: u16,
    /// `messages.len()` at build time.
    message_count: usize,
    /// `message_rev` at build time.
    last_block_rev: u64,
    /// The fleet layer's feed (#438): a collapsed command block previews
    /// only its headline and points at the side panel for the table. Set
    /// once per session — a session is a fleet or it is not.
    pub fleet: bool,
    /// Safety-rating badges of command blocks (#551): message index →
    /// (label, level). Set before each rebuild; a new rating bumps
    /// `message_rev`, which triggers the rebuild.
    pub safety_badges: HashMap<usize, (String, SafetyLevel)>,
    /// Log query details by block index (#584): summary and raw lines.
    pub log_details: HashMap<usize, crate::app::LogDetail>,
}

/// Maximum number of rendered lines to cache.
///
/// Raised from 500 (pre-cache) to 2000 — the cache makes per-frame cost
/// a simple slice, so a larger buffer is cheap and reduces the chance of
/// losing context when scrolling long conversations.
const MAX_CACHED_LINES: usize = 2000;

impl ChatLayoutCache {
    /// Create an empty cache (will always need a rebuild on first use).
    pub fn new() -> Self {
        Self {
            lines: Vec::new(),
            width: 0,
            message_count: 0,
            last_block_rev: 0,
            fleet: false,
            safety_badges: HashMap::new(),
            log_details: HashMap::new(),
        }
    }

    /// Returns `true` if the cache must be rebuilt for the given parameters.
    pub fn needs_rebuild(&self, messages: &[ChatBlock], width: u16, rev: u64) -> bool {
        self.width != width || self.message_count != messages.len() || self.last_block_rev != rev
    }

    /// Rebuild the cache from scratch.
    ///
    /// `collapsed` contains indices of blocks whose output is collapsed,
    /// computed by `App::collapsed_set()` from user overrides and defaults.
    pub fn rebuild(
        &mut self,
        messages: &[ChatBlock],
        width: u16,
        theme: &Theme,
        collapsed: &HashSet<usize>,
        rev: u64,
    ) {
        self.lines.clear();

        // Compute wrapping widths — mirrors the pre-refactor chat.rs logic.
        let inner = width as usize;
        let content_width = inner.saturating_sub(2).max(1); // "  " prefix
        let output_width = inner.saturating_sub(4).max(1); // "  | " prefix

        let glyphs = theme.glyphs();

        for (idx, msg) in messages.iter().enumerate() {
            let _is_collapsed = collapsed.contains(&idx);
            match msg {
                ChatBlock::User(text) => {
                    let text = strip_emoji(text);
                    self.push_header(
                        idx,
                        vec![Span::raw("  "), Span::styled("you", theme.user_style())],
                    );
                    for line in text.lines() {
                        for wrapped in wrap_text(line, content_width) {
                            self.push_body(idx, format!("  {wrapped}"));
                        }
                    }
                    self.push_spacer();
                }

                ChatBlock::Agent(text) => {
                    let text = strip_emoji(text);
                    self.push_header(
                        idx,
                        vec![Span::raw("  "), Span::styled("agent", theme.agent_style())],
                    );
                    let mut md_state = MarkdownState::default();
                    for line in text.lines() {
                        for wrapped in wrap_text(line, content_width) {
                            let mut spans = vec![Span::raw("  ")];
                            spans.extend(render_markdown_line(&wrapped, theme, &mut md_state));
                            self.push_body_spans(idx, spans);
                        }
                    }
                    self.push_spacer();
                }

                ChatBlock::Command {
                    command,
                    explanation,
                    output,
                    approved,
                    tool,
                } => {
                    let is_collapsed = collapsed.contains(&idx);

                    // Status glyph from Glyphs.
                    let status = if *approved {
                        Span::styled(format!("  {}", glyphs.success), theme.success_fg())
                    } else {
                        Span::styled(format!("  {}", glyphs.danger), theme.danger_fg())
                    };

                    // Arrow indicator from Glyphs.
                    let arrow = if output.is_some() {
                        if is_collapsed {
                            glyphs.collapse_arrow
                        } else {
                            glyphs.expand_arrow
                        }
                    } else {
                        " "
                    };

                    let mut header = vec![
                        Span::raw("  "),
                        Span::styled(format!("{} ", arrow), theme.warning_fg()),
                    ];
                    // Safety badge (#551) before the command.
                    if let Some((label, level)) = self.safety_badges.get(&idx) {
                        let style = match level {
                            SafetyLevel::Safe => theme.success_fg(),
                            SafetyLevel::Warn => theme.warning_fg(),
                            SafetyLevel::Danger => theme.danger_fg(),
                            SafetyLevel::Muted => theme.muted(),
                        };
                        header.push(Span::styled(format!("[{label}] "), style));
                    }
                    let is_logs = tool.as_ref().is_some_and(|tool| crate::app::is_log_tool(&tool.name));
                    let marker = if is_logs {
                        format!("{} ", glyphs.logs)
                    } else if tool
                        .as_ref()
                        .is_some_and(|tool| filar_agent::kube_tools::is_kube_tool_name(&tool.name))
                    {
                        format!("{} ", glyphs.kube)
                    } else {
                        "$ ".to_string()
                    };
                    header.push(Span::styled(marker, theme.warning_fg()));

                    // The header wraps at word boundaries (#682): a long
                    // command used to run past the right edge and lose its
                    // tail. Continuation rows align under the command text;
                    // the status glyph closes the last row, so its width is
                    // reserved on every row. A terminal too narrow for the
                    // decorations and a column of command keeps the command
                    // and drops the prefix and the indent — the words are
                    // the point (same rule as push_marked, #685 review).
                    let prefix_width: usize = header
                        .iter()
                        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                        .sum();
                    let status_width = UnicodeWidthStr::width(status.content.as_ref());
                    // A terminal too narrow for the decorations and a column
                    // of command keeps the command and drops the prefix and
                    // the indent — the words are the point (same rule as
                    // push_marked, #685 review); the status glyph is still
                    // reserved while it fits.
                    let compact = inner <= prefix_width + status_width;
                    let indent = if compact { 0 } else { prefix_width };
                    let with_status = inner > indent + status_width;
                    let reserve = indent + if with_status { status_width } else { 0 };
                    let avail = inner.saturating_sub(reserve).max(1);
                    // A multi-line command (heredoc) keeps its lines as
                    // header rows; raw `\n`/`\t` in a span desync the
                    // physical screen (#799).
                    let rows: Vec<String> = display_command(command)
                        .split('\n')
                        .flat_map(|line| wrap_words(line, avail))
                        .collect();
                    let last = rows.len() - 1;
                    for (row_idx, row) in rows.into_iter().enumerate() {
                        let mut line = if row_idx == 0 && !compact {
                            std::mem::take(&mut header)
                        } else if indent > 0 {
                            vec![Span::raw(" ".repeat(indent))]
                        } else {
                            Vec::new()
                        };
                        line.push(Span::styled(row, theme.command_style()));
                        if row_idx == last && with_status {
                            line.push(status.clone());
                        }
                        self.push_header(idx, line);
                    }

                    if !explanation.is_empty() {
                        for wrapped in wrap_text(&strip_emoji(explanation), output_width) {
                            self.push_output(idx, format!("  {} {}", glyphs.gutter, wrapped));
                        }
                    }
                    let detail = if is_logs { self.log_details.get(&idx).cloned() } else { None };
                    if let Some(detail) = &detail {
                        for wrapped in wrap_text(&detail.summary(), output_width) {
                            self.push_output(idx, format!("  {} {} {}", glyphs.gutter, glyphs.logs, wrapped));
                        }
                    }

                    if let Some(out) = output {
                        // Command stdout carries \r, backspaces and ANSI escapes.
                        // They must not reach the terminal: ratatui writes span
                        // content verbatim, and a stray \r moves the physical
                        // cursor out from under its buffer (#366).
                        let out = sanitize_output(out);
                        let all_lines: Vec<&str> = out.lines().collect();
                        let total = all_lines.len();

                        if is_collapsed {
                            let preview = if self.fleet { 1 } else { 5 };
                            for line in all_lines.iter().take(preview) {
                                for wrapped in wrap_text(line, output_width) {
                                    self.push_output(
                                        idx,
                                        format!("  {} {}", glyphs.gutter, wrapped),
                                    );
                                }
                            }
                            if total > preview {
                                let remaining = total - preview;
                                let panel = if self.fleet { " · table: ^J" } else { "" };
                                self.push_output_toggle(
                                    idx,
                                    format!(
                                        "  {} ... {} more lines - click to expand{panel}",
                                        glyphs.collapse_arrow, remaining
                                    ),
                                );
                            }
                        } else {
                            const MAX_EXPANDED_LINES: usize = 400;
                            for line in all_lines.iter().take(MAX_EXPANDED_LINES) {
                                for wrapped in wrap_text(line, output_width) {
                                    self.push_output(
                                        idx,
                                        format!("  {} {}", glyphs.gutter, wrapped),
                                    );
                                }
                            }
                            if total > MAX_EXPANDED_LINES {
                                let remaining = total - MAX_EXPANDED_LINES;
                                self.push_output(
                                    idx,
                                    format!("  ... truncated ({} more lines)", remaining),
                                );
                            }
                            // Expanded log query: the lines behind the fold.
                            if let Some(detail) = detail.as_ref().filter(|d| !d.raw.is_empty()) {
                                self.push_output(
                                    idx,
                                    format!("  {} lines ({} of {}):", glyphs.gutter, detail.raw.len(), detail.lines),
                                );
                                for raw in &detail.raw {
                                    let raw = sanitize_output(raw);
                                    for wrapped in wrap_text(&raw, output_width) {
                                        self.push_output(idx, format!("  {}   {}", glyphs.gutter, wrapped));
                                    }
                                }
                            }
                            if total > 5 || detail.as_ref().is_some_and(|d| !d.raw.is_empty()) {
                                self.push_output_toggle(
                                    idx,
                                    format!("  {} collapse", glyphs.expand_arrow),
                                );
                            }
                        }
                    }
                    self.push_spacer();
                }

                ChatBlock::Error(text) => {
                    self.push_marked(idx, glyphs.danger, theme.error_style(), &strip_emoji(text), inner);
                    self.push_spacer();
                }

                ChatBlock::System(text) => {
                    self.push_marked(idx, glyphs.middle_dot, theme.muted(), &strip_emoji(text), inner);
                    self.push_spacer();
                }

                // The summary that replaced the compacted head (#377).
                // Collapsed by default, expandable like command output: it is
                // context the user may want to audit, not part of the
                // conversation they actually had.
                ChatBlock::Summary {
                    text,
                    replaced_blocks,
                } => {
                    let is_collapsed = collapsed.contains(&idx);
                    let arrow = if is_collapsed {
                        glyphs.collapse_arrow
                    } else {
                        glyphs.expand_arrow
                    };

                    self.push_header(
                        idx,
                        vec![
                            Span::raw("  "),
                            Span::styled(format!("{} ", arrow), theme.muted()),
                            Span::styled(
                                format!("History compacted - {replaced_blocks} blocks summarised"),
                                theme.muted(),
                            ),
                        ],
                    );

                    if !is_collapsed {
                        for line in strip_emoji(text).lines() {
                            for wrapped in wrap_text(line, output_width) {
                                self.push_output(idx, format!("  {} {}", glyphs.gutter, wrapped));
                            }
                        }
                        self.push_output_toggle(idx, format!("  {} collapse", glyphs.expand_arrow));
                    } else {
                        self.push_output_toggle(
                            idx,
                            format!("  {} click to show the summary", glyphs.collapse_arrow),
                        );
                    }
                    self.push_spacer();
                }
            }
        }

        // Truncate to the last MAX_CACHED_LINES to bound memory.
        if self.lines.len() > MAX_CACHED_LINES {
            let start = self.lines.len() - MAX_CACHED_LINES;
            self.lines.drain(0..start);
        }

        self.width = width;
        self.message_count = messages.len();
        self.last_block_rev = rev;
    }

    // ----- Internal push helpers -------------------------------------------

    fn push_header(&mut self, idx: usize, spans: Vec<Span<'static>>) {
        self.lines.push(RenderedLine {
            line: Line::from(spans),
            block_index: Some(idx),
            region: LineRegion::Header,
        });
    }

    fn push_body(&mut self, idx: usize, text: String) {
        self.lines.push(RenderedLine {
            line: Line::from(text),
            block_index: Some(idx),
            region: LineRegion::Body,
        });
    }

    /// A system line or an error (#628): `  <marker> text`, wrapped to
    /// `width` columns. The marker is on the first row only; continuation
    /// rows are indented under the text, in the same style. A line break in
    /// the text starts a new row; trailing empty lines are dropped.
    fn push_marked(&mut self, idx: usize, marker: &str, style: Style, text: &str, width: usize) {
        let lead = format!("  {marker} ");
        let lead_width = UnicodeWidthStr::width(lead.as_str());
        // A terminal too narrow for the lead and a character of text keeps
        // the text and drops the marker and indent: the words are the point
        // (#628 review).
        let compact = width <= lead_width;
        let indent = if compact { 0 } else { lead_width };
        let text_width = width.saturating_sub(indent).max(1);
        let mut rows: Vec<String> = text
            .trim_end()
            .lines()
            .flat_map(|line| wrap_words(&expand_tabs(line), text_width))
            .collect();
        if rows.is_empty() {
            rows.push(String::new());
        }
        let mut rows = rows.into_iter();
        let first = rows.next().unwrap_or_default();
        let first_row = if compact {
            vec![Span::styled(first, style)]
        } else {
            vec![
                Span::raw("  "),
                Span::styled(format!("{marker} "), style),
                Span::styled(first, style),
            ]
        };
        self.push_header(idx, first_row);
        for row in rows {
            self.push_body_spans(idx, vec![Span::raw(" ".repeat(indent)), Span::styled(row, style)]);
        }
    }

    fn push_body_spans(&mut self, idx: usize, spans: Vec<Span<'static>>) {
        self.lines.push(RenderedLine {
            line: Line::from(spans),
            block_index: Some(idx),
            region: LineRegion::Body,
        });
    }

    fn push_output(&mut self, idx: usize, text: String) {
        self.lines.push(RenderedLine {
            line: Line::from(text),
            block_index: Some(idx),
            region: LineRegion::Output,
        });
    }

    fn push_output_toggle(&mut self, idx: usize, text: String) {
        self.lines.push(RenderedLine {
            line: Line::from(text),
            block_index: Some(idx),
            region: LineRegion::OutputToggle,
        });
    }

    fn push_spacer(&mut self) {
        self.lines.push(RenderedLine {
            line: Line::from(""),
            block_index: None,
            region: LineRegion::Spacer,
        });
    }
}

impl Default for ChatLayoutCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Wrap `line` to `width` columns at spaces (#628); a word wider than the
/// row is cut by [`wrap_text`]. Messages are prose with paths and names, and
/// a break inside "Hosts" reads worse than a short row.
fn wrap_words(line: &str, width: usize) -> Vec<String> {
    // Each word with the spaces before it: indentation and repeated spaces
    // are kept; only the run of spaces at a break is dropped (#628 review).
    let mut tokens: Vec<(&str, &str)> = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        let (sep, after) = rest.split_at(spaces);
        let end = after.find(' ').unwrap_or(after.len());
        let (word, tail) = after.split_at(end);
        tokens.push((sep, word));
        rest = tail;
    }
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut started = false; // a row of this line is open (even if empty)
    for (sep, word) in tokens {
        // The line's own indentation stays; a break eats the spaces before
        // the word that starts the new row.
        let piece = if !started || !current.is_empty() {
            format!("{sep}{word}")
        } else {
            word.to_string()
        };
        let piece_width = UnicodeWidthStr::width(piece.as_str());
        if current_width + piece_width <= width {
            current.push_str(&piece);
            current_width += piece_width;
            started = true;
            continue;
        }
        let piece = if current.is_empty() { piece } else { word.to_string() };
        if !current.is_empty() {
            rows.push(std::mem::take(&mut current));
        }
        started = true;
        let piece_width = UnicodeWidthStr::width(piece.as_str());
        if piece_width <= width {
            current = piece;
            current_width = piece_width;
        } else {
            let mut pieces = wrap_text(&piece, width);
            let last = pieces.pop().unwrap_or_default();
            rows.extend(pieces);
            current_width = UnicodeWidthStr::width(last.as_str());
            current = last;
        }
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_messages() -> Vec<ChatBlock> {
        vec![
            ChatBlock::User("Hello".into()),
            ChatBlock::Agent("Hi there".into()),
            ChatBlock::System("connected".into()),
        ]
    }

    #[test]
    fn cache_invalidates_on_width_change() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();
        let msgs = sample_messages();

        // Initial build at width 80.
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);
        assert!(!cache.needs_rebuild(&msgs, 80, 1));

        // Width changed → needs rebuild.
        assert!(cache.needs_rebuild(&msgs, 60, 1));
    }

    #[test]
    fn cache_invalidates_on_message_added() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();
        let msgs = sample_messages();

        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);
        assert!(!cache.needs_rebuild(&msgs, 80, 1));

        // Message added → needs rebuild.
        let mut more = msgs.clone();
        more.push(ChatBlock::User("extra".into()));
        assert!(cache.needs_rebuild(&more, 80, 1));
    }

    #[test]
    fn cache_invalidates_on_rev_change() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();
        let msgs = sample_messages();

        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);
        assert!(!cache.needs_rebuild(&msgs, 80, 1));

        // Same messages, same width, but rev changed (e.g. last block mutated).
        assert!(cache.needs_rebuild(&msgs, 80, 2));
    }

    #[test]
    fn cache_does_not_rebuild_on_same_params() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();
        let msgs = sample_messages();

        // Build once.
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);
        let line_count = cache.lines.len();
        assert!(line_count > 0);

        // Check again with identical parameters → should NOT need rebuild.
        assert!(!cache.needs_rebuild(&msgs, 80, 1));

        // Rebuild anyway to verify line count is stable.
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);
        assert_eq!(cache.lines.len(), line_count);
    }

    fn row_text(line: &RenderedLine) -> String {
        line.line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn block_rows(cache: &ChatLayoutCache, idx: usize) -> Vec<String> {
        cache
            .lines
            .iter()
            .filter(|l| l.block_index == Some(idx))
            .map(row_text)
            .collect()
    }

    #[test]
    fn long_system_lines_and_errors_wrap_instead_of_being_cut() {
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let hint = "Debug-контейнер недоступен: у кластера kind-filar-k8s пуст debug_images (лаунчер → Hosts → Debug images)";
        let error = "Не удалось войти в под filar-k8s-noshell-1, вкладка осталась на кластере kind-filar-k8s: в контейнере нет /bin/sh";
        let msgs = vec![ChatBlock::System(hint.into()), ChatBlock::Error(error.into())];
        cache.rebuild(&msgs, 40, &theme, &HashSet::new(), 1);
        for (idx, text) in [(0, hint), (1, error)] {
            let rows = block_rows(&cache, idx);
            assert!(rows.len() > 1, "{rows:?}");
            for row in &rows {
                assert!(UnicodeWidthStr::width(row.as_str()) <= 40, "{row:?}");
            }
            // The ASCII theme (Windows conhost, CI) uses `-` as the dot, which
            // the text itself contains: compare row prefixes, not substrings.
            let marker = if idx == 0 { theme.glyphs().middle_dot } else { theme.glyphs().danger };
            let lead = format!("  {marker} ");
            let indent = " ".repeat(UnicodeWidthStr::width(lead.as_str()));
            assert!(rows[0].starts_with(&lead), "{rows:?}");
            assert!(
                rows[1..].iter().all(|r| r.starts_with(&indent) && !r.starts_with(&lead)),
                "marker only first, continuations indented: {rows:?}"
            );
            // A break eats exactly one space here (the text has single
            // spaces), so the rows joined by one space are the text.
            let joined = std::iter::once(&rows[0][lead.len()..])
                .chain(rows[1..].iter().map(|r| &r[indent.len()..]))
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(joined, text, "whole text kept, spaces included");
        }
        let first_block_rows = cache.lines.iter().filter(|l| l.block_index == Some(0)).count();
        assert_eq!(cache.lines[0].region, LineRegion::Header);
        assert!(cache.lines[1..first_block_rows].iter().all(|l| l.region == LineRegion::Body));
    }

    #[test]
    fn line_breaks_in_a_system_line_are_rows_and_short_lines_are_unchanged() {
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let msgs = vec![
            ChatBlock::System("first\nsecond\n\n".into()),
            ChatBlock::System("connected".into()),
        ];
        cache.rebuild(&msgs, 80, &theme, &HashSet::new(), 1);
        let dot = theme.glyphs().middle_dot;
        assert_eq!(block_rows(&cache, 0), vec![format!("  {dot} first"), "    second".to_string()]);
        assert_eq!(block_rows(&cache, 1), vec![format!("  {dot} connected")]);
    }

    #[test]
    fn the_ascii_dot_is_not_confused_with_a_hyphen_in_the_text() {
        // What Windows conhost (and CI there) renders; the text has hyphens.
        let theme = Theme::default_dark();
        let dot = super::super::theme::Glyphs::ASCII.middle_dot;
        let mut cache = ChatLayoutCache::new();
        cache.push_marked(0, dot, theme.muted(), "Debug-контейнер недоступен: у кластера kind-filar-k8s", 30);
        let rows = block_rows(&cache, 0);
        assert!(rows[0].starts_with(&format!("  {dot} Debug-")), "{rows:?}");
        assert!(rows[1..].iter().all(|r| r.starts_with("    ") && !r.starts_with(&format!("  {dot} "))), "{rows:?}");
    }

    #[test]
    fn a_terminal_narrower_than_the_marker_keeps_all_the_text() {
        let theme = Theme::default_dark();
        for width in [1usize, 2, 3, 4] {
            let mut cache = ChatLayoutCache::new();
            cache.push_marked(0, theme.glyphs().middle_dot, theme.muted(), "abc def ghi", width);
            let rows = block_rows(&cache, 0);
            for row in &rows {
                assert!(UnicodeWidthStr::width(row.as_str()) <= width, "{width}: {rows:?}");
            }
            assert_eq!(rows.concat().replace(' ', ""), "abcdefghi", "{width}: nothing cut away: {rows:?}");
        }
        // Wide enough for the lead and text: the marker is back.
        let mut cache = ChatLayoutCache::new();
        cache.push_marked(0, theme.glyphs().middle_dot, theme.muted(), "abc", 5);
        assert!(block_rows(&cache, 0)[0].starts_with(&format!("  {} ", theme.glyphs().middle_dot)));
    }

    #[test]
    fn indentation_repeated_spaces_and_tabs_survive_wrapping() {
        assert_eq!(wrap_words("   indented  twice", 40), vec!["   indented  twice"]);
        assert_eq!(wrap_words("  key:   value  next", 14), vec!["  key:   value", "next"]);
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        cache.push_marked(0, theme.glyphs().middle_dot, theme.muted(), "a\tb", 40);
        let rows = block_rows(&cache, 0);
        assert_eq!(rows[0], format!("  {} a       b", theme.glyphs().middle_dot), "tab expanded to a stop");
    }

    #[test]
    fn system_lines_break_between_words() {
        assert_eq!(
            wrap_words("пуст debug_images (лаунчер → Hosts → Debug images)", 20),
            vec!["пуст debug_images", "(лаунчер → Hosts →", "Debug images)"]
        );
        // A word wider than the row is cut, and the rest continues after it.
        assert_eq!(wrap_words("ab /very/long/path cd", 6), vec!["ab", "/very/", "long/p", "ath cd"]);
        assert_eq!(wrap_words("", 10), vec![String::new()]);
    }

    #[test]
    fn wide_characters_wrap_by_width_not_by_count() {
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        // The feed strips CJK (`strip_emoji`), so the wrapping helper is
        // driven directly: width is counted in columns.
        cache.push_marked(0, theme.glyphs().danger, theme.error_style(), "集群集群集群集群集群集群", 14);
        let rows = block_rows(&cache, 0);
        assert!(rows.len() >= 3, "{rows:?}");
        assert!(rows.iter().all(|r| UnicodeWidthStr::width(r.as_str()) <= 14), "{rows:?}");
    }

    #[test]
    fn rendered_lines_have_correct_regions() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();

        let msgs = vec![ChatBlock::User("hello".into())];
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);

        // Expected: Header, Body, Spacer (3 lines for a single-line user message).
        assert_eq!(cache.lines.len(), 3);
        assert_eq!(cache.lines[0].region, LineRegion::Header);
        assert_eq!(cache.lines[0].block_index, Some(0));
        assert_eq!(cache.lines[1].region, LineRegion::Body);
        assert_eq!(cache.lines[1].block_index, Some(0));
        assert_eq!(cache.lines[2].region, LineRegion::Spacer);
        assert_eq!(cache.lines[2].block_index, None);
    }

    #[test]
    fn a_rated_command_shows_its_badge_before_the_command() {
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let long = format!("echo {}", "x".repeat(300));
        let msgs = vec![ChatBlock::Command {
            command: long,
            explanation: String::new(),
            output: Some("ok".into()),
            approved: true,
            tool: None,
        }];
        // The header wraps a long command over several rows (#682), so the
        // badge is looked up in the joined text of all header rows with
        // whitespace collapsed: the continuation-row indent differs with and
        // without the badge.
        let header_text = |cache: &ChatLayoutCache| -> String {
            cache
                .lines
                .iter()
                .filter(|l| l.region == LineRegion::Header)
                .flat_map(|l| l.line.spans.iter())
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        cache
            .safety_badges
            .insert(0, ("~62%".into(), SafetyLevel::Warn));
        cache.rebuild(&msgs, 80, &theme, &HashSet::new(), 1);
        let header = header_text(&cache);
        let badge = header.find("[~62%]").expect("badge in the header");
        assert!(badge < header.find("$ echo").unwrap(), "{header}");
        let with_badge = cache.lines[0].line.spans.len();

        // Without a badge the header is exactly the same minus the badge
        // span — structurally, not by text: the ASCII glyph set on Windows
        // draws the status as `[ok]` (#551).
        cache.safety_badges.clear();
        cache.rebuild(&msgs, 80, &theme, &HashSet::new(), 2);
        let plain = header_text(&cache);
        assert_eq!(cache.lines[0].line.spans.len(), with_badge - 1);
        // The wrap cuts the long word at different columns with and without
        // the badge, so compare with all whitespace removed.
        let squash = |s: &str| s.split_whitespace().collect::<String>();
        assert_eq!(squash(&header.replacen("[~62%]", "", 1)), squash(&plain));
    }

    #[test]
    fn a_long_command_wraps_in_the_header_and_stays_whole() {
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let command = "grep -q 'net.ipv6' /etc/sysctl.conf && cat >> /etc/sysctl.conf << 'EOF' && sysctl --system --load --apply --verbose"
            .to_string();
        let msgs = vec![ChatBlock::Command {
            command: command.clone(),
            explanation: String::new(),
            output: None,
            approved: true,
            tool: None,
        }];
        let width: usize = 60;
        cache.rebuild(&msgs, width as u16, &theme, &HashSet::new(), 1);

        let header_rows: Vec<&RenderedLine> = cache
            .lines
            .iter()
            .filter(|l| l.region == LineRegion::Header)
            .collect();
        assert!(
            header_rows.len() > 1,
            "the long command must wrap, got {} row(s)",
            header_rows.len()
        );

        // No row runs past the right edge, and the whole command survives.
        let mut joined = String::new();
        for row in &header_rows {
            let text: String = row.line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                UnicodeWidthStr::width(text.as_str()) <= width,
                "header row wider than the terminal: {text:?}"
            );
            joined.push_str(&text);
        }
        let squashed: String = joined.split_whitespace().collect();
        let want: String = command.split_whitespace().collect();
        assert!(squashed.contains(&want), "the command must stay whole: {joined}");

        // Continuation rows align under the command text.
        let first_prefix_width: usize = header_rows[0]
            .line
            .spans
            .iter()
            .take_while(|s| !s.content.ends_with("$ "))
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum::<usize>()
            + 2; // the "$ " marker itself
        let indent = &header_rows[1].line.spans[0];
        assert_eq!(
            UnicodeWidthStr::width(indent.content.as_ref()),
            first_prefix_width,
            "continuation indent must align under the command: {indent:?}"
        );
    }

    #[test]
    fn a_multi_line_command_keeps_its_lines_without_control_chars() {
        // #799: header rows never carry `\n`, `\r`, `\t` or ESC, every row
        // fits the width, and each line of the heredoc gets rows of its own,
        // aligned under the command.
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let command = "cat > /tmp/x.conf << EOF\r\nbase {\n\tlog = on;\x1b[31m\n}\nEOF".to_string();
        let msgs = vec![ChatBlock::Command {
            command: command.clone(),
            explanation: String::new(),
            output: None,
            approved: true,
            tool: None,
        }];
        let width: usize = 60;
        cache.rebuild(&msgs, width as u16, &theme, &HashSet::new(), 1);
        let rows: Vec<String> = cache
            .lines
            .iter()
            .filter(|l| l.region == LineRegion::Header)
            .map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        for row in &rows {
            assert!(!row.chars().any(|c| c.is_control()), "control char in {row:?}");
            assert!(UnicodeWidthStr::width(row.as_str()) <= width, "too wide: {row:?}");
        }
        assert!(rows.len() >= 5, "one row per heredoc line at least: {rows:#?}");
        assert!(rows.iter().any(|r| r.contains("        log = on;^[[31m")), "{rows:#?}");
        assert!(rows.last().is_some_and(|r| r.contains("EOF")), "{rows:#?}");
        // The block itself is untouched: the executor runs the original.
        match &msgs[0] {
            ChatBlock::Command { command: c, .. } => assert_eq!(c, &command),
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_narrow_terminal_drops_decorations_instead_of_overflowing() {
        // With no room left after the prefix, the header goes compact: the
        // command rows fit the width instead of overflowing it (#685 review).
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let msgs = vec![ChatBlock::Command {
            command: "systemctl restart networking.service".into(),
            explanation: String::new(),
            output: None,
            approved: true,
            tool: None,
        }];
        for (badge, width) in [(false, 6u16), (true, 6u16), (false, 4u16)] {
            cache.safety_badges.clear();
            if badge {
                cache.safety_badges.insert(0, ("!".into(), SafetyLevel::Danger));
            }
            cache.rebuild(&msgs, width, &theme, &HashSet::new(), 1);
            let header_rows: Vec<&RenderedLine> = cache
                .lines
                .iter()
                .filter(|l| l.region == LineRegion::Header)
                .collect();
            assert!(header_rows.len() > 1, "width {width}: the command must wrap");
            for row in &header_rows {
                let text: String = row.line.spans.iter().map(|s| s.content.as_ref()).collect();
                assert!(
                    UnicodeWidthStr::width(text.as_str()) <= width as usize,
                    "width {width}, badge {badge}: header row overflows: {text:?}"
                );
            }
            // …and the whole command must survive the wrap, not merely fit.
            let joined: String = header_rows
                .iter()
                .flat_map(|r| r.line.spans.iter())
                .map(|s| s.content.as_ref())
                .collect();
            let squashed: String = joined.split_whitespace().collect();
            let want: String = "systemctl restart networking.service"
                .split_whitespace()
                .collect();
            assert!(
                squashed.contains(&want),
                "width {width}, badge {badge}: the command must stay whole: {joined}"
            );
        }
    }

    #[test]
    fn command_block_expanded_shows_collapse_toggle() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();

        let long_output = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let msgs = vec![ChatBlock::Command {
            command: "test".into(),
            explanation: "expl".into(),
            output: Some(long_output),
            approved: true,
            tool: None,
        }];
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);

        // Expanded: Header, Output (expl), Output x50, OutputToggle (▾ collapse), Spacer.
        let has_toggle = cache
            .lines
            .iter()
            .any(|l| l.region == LineRegion::OutputToggle);
        assert!(
            has_toggle,
            "expected a ▾ collapse toggle for expanded long output"
        );
        let has_output = cache.lines.iter().any(|l| l.region == LineRegion::Output);
        assert!(has_output, "expected Output lines");

        // The toggle text should say "collapse", not "more lines".
        let toggle = cache
            .lines
            .iter()
            .find(|l| l.region == LineRegion::OutputToggle)
            .unwrap();
        let toggle_text = format!("{}", toggle.line);
        assert!(
            toggle_text.contains("collapse"),
            "toggle should say collapse, got: {toggle_text}"
        );
    }

    #[test]
    fn command_block_collapsed_shows_5_lines_and_expand_toggle() {
        let theme = Theme::default_dark();
        let mut collapsed = HashSet::new();
        collapsed.insert(0);
        let mut cache = ChatLayoutCache::new();

        let long_output = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let msgs = vec![ChatBlock::Command {
            command: "test".into(),
            explanation: "".into(),
            output: Some(long_output),
            approved: true,
            tool: None,
        }];
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);

        // Collapsed: Header, Output x5, OutputToggle (▸ … 45 more lines), Spacer.
        let output_count = cache
            .lines
            .iter()
            .filter(|l| l.region == LineRegion::Output)
            .count();
        assert_eq!(
            output_count, 5,
            "collapsed block should show exactly 5 output lines"
        );

        let toggle = cache
            .lines
            .iter()
            .find(|l| l.region == LineRegion::OutputToggle);
        assert!(
            toggle.is_some(),
            "collapsed block should have a toggle line"
        );
        let toggle_text = format!("{}", toggle.unwrap().line);
        assert!(
            toggle_text.contains("more lines"),
            "toggle should mention more lines, got: {toggle_text}"
        );
        assert!(
            toggle_text.contains("45"),
            "toggle should say 45 more lines, got: {toggle_text}"
        );
    }

    #[test]
    fn command_block_short_output_has_no_toggle() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();

        let short_output = "line 1\nline 2\nline 3";
        let msgs = vec![ChatBlock::Command {
            command: "echo".into(),
            explanation: "".into(),
            output: Some(short_output.into()),
            approved: true,
            tool: None,
        }];
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);

        // Short output: Header, Output x3, Spacer — no toggle.
        let has_toggle = cache
            .lines
            .iter()
            .any(|l| l.region == LineRegion::OutputToggle);
        assert!(!has_toggle, "short output should not have a toggle line");
    }

    #[test]
    fn command_block_header_has_arrow_and_status() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();

        let msgs = vec![
            ChatBlock::Command {
                command: "ls".into(),
                explanation: "".into(),
                output: Some("file1\nfile2".into()),
                approved: true,
                tool: None,
            },
            ChatBlock::Command {
                command: "rm".into(),
                explanation: "".into(),
                output: Some("".into()),
                approved: false,
                tool: None,
            },
        ];
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);

        // First header: expanded arrow, $ ls, success glyph.
        let glyphs = theme.glyphs();
        let header0 = &cache.lines[0];
        assert_eq!(header0.region, LineRegion::Header);
        let header0_text = format!("{}", header0.line);
        assert!(
            header0_text.contains(glyphs.expand_arrow),
            "expanded header should have expand arrow, got: {header0_text}"
        );
        assert!(
            header0_text.contains("ls"),
            "header should contain command, got: {header0_text}"
        );
        assert!(
            header0_text.contains(glyphs.success),
            "approved header should have success glyph, got: {header0_text}"
        );

        // Find the second header (skip first block's lines + spacer).
        let header1 = cache
            .lines
            .iter()
            .find(|l| l.region == LineRegion::Header && l.block_index == Some(1))
            .unwrap();
        let header1_text = format!("{}", header1.line);
        assert!(
            header1_text.contains(glyphs.danger),
            "denied header should have danger glyph, got: {header1_text}"
        );
        assert!(
            header1_text.contains("rm"),
            "header should contain command, got: {header1_text}"
        );
    }

    #[test]
    fn kubernetes_tool_block_uses_the_cluster_marker_and_collapses_output() {
        let theme = Theme::default_dark();
        let mut cache = ChatLayoutCache::new();
        let output = (0..8)
            .map(|i| format!("pod-{i} Running"))
            .collect::<Vec<_>>()
            .join("\n");
        let msgs = vec![ChatBlock::Command {
            command: "k8s_get pods -l app=web".into(),
            explanation: String::new(),
            output: Some(output),
            approved: true,
            tool: Some(filar_core::ToolInvocation {
                name: "k8s_get".into(),
                arguments: serde_json::json!({"resource": "pods", "selector": "app=web"}),
            }),
        }];
        cache.rebuild(&msgs, 100, &theme, &HashSet::from([0]), 1);

        let header = format!("{}", cache.lines[0].line);
        assert!(
            header.contains(&format!("{} k8s_get pods -l app=web", theme.glyphs().kube)),
            "{header}"
        );
        assert!(!header.contains("$ k8s_get"), "{header}");
        assert!(cache
            .lines
            .iter()
            .any(|line| format!("{}", line.line).contains("pod-0 Running")));
        assert!(cache.lines.iter().any(|line| {
            line.region == LineRegion::OutputToggle
                && format!("{}", line.line).contains("3 more lines")
        }));
    }

    #[test]
    fn command_block_no_output_has_no_arrow() {
        let theme = Theme::default_dark();
        let collapsed = HashSet::new();
        let mut cache = ChatLayoutCache::new();

        let msgs = vec![ChatBlock::Command {
            command: "pending".into(),
            explanation: "".into(),
            output: None,
            approved: false,
            tool: None,
        }];
        cache.rebuild(&msgs, 80, &theme, &collapsed, 1);

        let header = &cache.lines[0];
        let header_text = format!("{}", header.line);
        let g = theme.glyphs();
        assert!(
            !header_text.contains(g.collapse_arrow) && !header_text.contains(g.expand_arrow),
            "no-output block should not have arrow, got: {header_text}"
        );
    }
}
