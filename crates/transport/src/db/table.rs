//! Text rendering of a query result set, psql-style, with row and byte caps.

/// Widest a column is padded to. A longer value is printed whole but does
/// not widen the column, so one huge cell cannot multiply into padding on
/// every other row.
const MAX_ALIGN_WIDTH: usize = 64;

/// A result set rendered as text, with what had to be cut off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedTable {
    /// The aligned table followed by a `(N rows)` line.
    pub text: String,
    /// Rows rendered.
    pub rows: usize,
    /// Whether rows were dropped by a limit.
    pub truncated: bool,
}

/// Render `columns` and `rows` (`None` = SQL NULL) as an aligned table.
///
/// Rows past `max_rows`, or past `max_bytes` of cell text, are dropped and a
/// note says so; `truncated_upstream` adds the same note when the caller
/// stopped reading the result early. Control characters in cells are escaped
/// so a value cannot break the layout.
pub fn render_table(
    columns: &[String],
    rows: &[Vec<Option<String>>],
    max_rows: usize,
    max_bytes: usize,
    truncated_upstream: bool,
) -> RenderedTable {
    let mut kept: Vec<Vec<String>> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = truncated_upstream;
    for row in rows {
        if kept.len() >= max_rows {
            truncated = true;
            break;
        }
        let cells: Vec<String> = row
            .iter()
            .map(|c| c.as_deref().map_or_else(|| "NULL".to_string(), escape_cell))
            .collect();
        let row_bytes: usize = cells.iter().map(String::len).sum();
        if bytes + row_bytes > max_bytes {
            truncated = true;
            break;
        }
        bytes += row_bytes;
        kept.push(cells);
    }

    let headers: Vec<String> = columns.iter().map(|c| escape_cell(c)).collect();
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|h| h.chars().count().min(MAX_ALIGN_WIDTH))
        .collect();
    for row in &kept {
        for (i, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(cell.chars().count().min(MAX_ALIGN_WIDTH));
            }
        }
    }

    let mut text = String::new();
    if !headers.is_empty() {
        text.push_str(&format_line(&headers, &widths));
        let rule: Vec<String> = widths.iter().map(|w| "-".repeat(w + 2)).collect();
        text.push_str(&rule.join("+"));
        text.push('\n');
        for row in &kept {
            text.push_str(&format_line(row, &widths));
        }
    }
    let n = kept.len();
    text.push_str(&format!("({n} {})\n", if n == 1 { "row" } else { "rows" }));
    if truncated {
        text.push_str(&format!(
            "(output truncated: only the first {n} rows are shown; limits are {max_rows} rows and {max_bytes} bytes)\n"
        ));
    }
    RenderedTable {
        text,
        rows: n,
        truncated,
    }
}

fn format_line(cells: &[String], widths: &[usize]) -> String {
    let parts: Vec<String> = widths
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let cell = cells.get(i).map(String::as_str).unwrap_or("");
            let pad = w.saturating_sub(cell.chars().count());
            format!(" {cell}{} ", " ".repeat(pad))
        })
        .collect();
    let mut line = parts.join("|");
    let trimmed = line.trim_end().len();
    line.truncate(trimmed);
    line.push('\n');
    line
}

/// Escape control characters so a value cannot break the table layout.
/// Idempotent on its own output (a backslash is left as is).
pub(crate) fn escape_cell(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn renders_an_aligned_table() {
        let rows = vec![
            vec![Some("1".into()), Some("alice".into())],
            vec![Some("22".into()), None],
        ];
        let t = render_table(&cols(&["id", "name"]), &rows, 10, 1000, false);
        assert_eq!(
            t.text,
            " id | name\n----+-------\n 1  | alice\n 22 | NULL\n(2 rows)\n"
        );
        assert!(!t.truncated);
    }

    #[test]
    fn row_limit_cuts_and_says_so() {
        let rows: Vec<_> = (0..5).map(|i| vec![Some(i.to_string())]).collect();
        let t = render_table(&cols(&["n"]), &rows, 3, 1000, false);
        assert_eq!(t.rows, 3);
        assert!(t.truncated);
        assert!(t.text.contains("output truncated"), "{}", t.text);
    }

    #[test]
    fn byte_limit_cuts_and_says_so() {
        let rows: Vec<_> = (0..5).map(|_| vec![Some("x".repeat(10))]).collect();
        let t = render_table(&cols(&["v"]), &rows, 100, 25, false);
        assert_eq!(t.rows, 2);
        assert!(t.truncated);
    }

    #[test]
    fn control_characters_are_escaped() {
        let rows = vec![vec![Some("a\nb\u{1b}".into())]];
        let t = render_table(&cols(&["v"]), &rows, 10, 100, false);
        assert!(t.text.contains("a\\nb\\u{1b}"), "{}", t.text);
    }

    #[test]
    fn one_huge_cell_does_not_pad_every_row() {
        let mut rows = vec![vec![Some("x".repeat(10_000)), Some("a".into())]];
        rows.extend((0..100).map(|_| vec![Some(String::new()), Some("b".into())]));
        let t = render_table(&cols(&["big", "v"]), &rows, 1000, usize::MAX, false);
        assert!(t.text.len() < 10_000 + 101 * (MAX_ALIGN_WIDTH + 10), "{}", t.text.len());
    }

    #[test]
    fn statement_without_columns_shows_the_count_only() {
        let t = render_table(&[], &[], 10, 100, false);
        assert_eq!(t.text, "(0 rows)\n");
    }
}
