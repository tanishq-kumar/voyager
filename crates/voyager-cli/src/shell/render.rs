//! Interactive table rendering for the shell.
//!
//! These helpers are only used when the shell is attached to a colour-capable
//! terminal. Non-TTY, `NO_COLOR`, `:export` and `voyager exec` keep the shared
//! renderer from `output.rs`/`exec_cmd.rs` unchanged.

use std::fmt::Write as _;

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};
use voyager_drivers::ResultValue;
use voyager_drivers::value::{ResultMap, ResultNode, ResultRelationship};

use crate::exec_cmd::cell_text;
use crate::output::{OutputWriter, StyleRole, sanitize_terminal_text};

/// Whether the enhanced interactive table treatment applies.
pub(super) fn interactive_table_enabled(out: &OutputWriter) -> bool {
    out.settings().stdout_tty && out.settings().stdout_color
}

/// Width of the attached terminal, falling back to `COLUMNS` and then 80.
pub(super) fn terminal_width() -> usize {
    let detected = crossterm::terminal::size()
        .ok()
        .map(|(columns, _)| usize::from(columns));
    let columns_env = std::env::var("COLUMNS").ok();
    resolve_terminal_width(detected, columns_env.as_deref())
}

pub(super) fn resolve_terminal_width(detected: Option<usize>, columns_env: Option<&str>) -> usize {
    detected
        .filter(|columns| *columns > 0)
        .or_else(|| {
            columns_env
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|columns| *columns > 0)
        })
        .unwrap_or(80)
        .max(5)
}

/// One rendered table cell before styling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TableCell {
    pub(super) text: String,
    pub(super) null: bool,
}

impl TableCell {
    fn plain(text: String) -> Self {
        Self { text, null: false }
    }

    fn null() -> Self {
        Self {
            text: "NULL".to_string(),
            null: true,
        }
    }
}

/// Result of rendering a table that may have been clipped to the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RenderedTable {
    pub(super) text: String,
    pub(super) truncated: bool,
}

/// Converts one result value into its interactive table cell.
pub(super) fn interactive_cell(value: &ResultValue) -> TableCell {
    match value {
        ResultValue::Null => TableCell::null(),
        ResultValue::Node(node) => TableCell::plain(compact_node(node)),
        ResultValue::Relationship(relationship) => {
            TableCell::plain(compact_relationship(relationship))
        }
        other => TableCell::plain(cell_text(other, "NULL")),
    }
}

/// Formats a node compactly for a table cell.
pub(super) fn compact_node(node: &ResultNode) -> String {
    let mut out = String::from("(");
    if node.labels.is_empty() {
        out.push(':');
    } else {
        for label in &node.labels {
            out.push(':');
            out.push_str(label);
        }
    }
    out.push_str(&compact_properties(&node.properties));
    out.push(')');
    out
}

/// Formats a relationship compactly for a table cell.
pub(super) fn compact_relationship(relationship: &ResultRelationship) -> String {
    let mut out = String::from("[:");
    out.push_str(&relationship.rel_type);
    out.push_str(&compact_properties(&relationship.properties));
    out.push(']');
    out
}

fn compact_properties(properties: &ResultMap) -> String {
    if properties.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for (index, (key, value)) in properties.iter().enumerate() {
        if index == 1 {
            parts.push("…".to_string());
            break;
        }
        parts.push(format!("{key}: {}", compact_property_value(value)));
    }
    format!(" {{{}}}", parts.join(", "))
}

fn compact_property_value(value: &ResultValue) -> String {
    match value {
        ResultValue::Null => "null".to_string(),
        ResultValue::Str(text) => {
            serde_json::to_string(text.as_ref()).unwrap_or_else(|_| format!("\"{text}\""))
        }
        ResultValue::Node(node) => compact_node(node),
        ResultValue::Relationship(relationship) => compact_relationship(relationship),
        ResultValue::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(compact_property_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ResultValue::Map(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!("{key}: {}", compact_property_value(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ResultValue::Json(raw) => raw.to_string(),
        other => cell_text(other, "null"),
    }
}

fn display_width(text: &str) -> usize {
    text.width()
}

fn expand_tabs(text: &str) -> String {
    const TAB_WIDTH: usize = 4;
    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = TAB_WIDTH - (column % TAB_WIDTH);
            out.push_str(&" ".repeat(spaces));
            column += spaces;
        } else {
            out.push(ch);
            column += ch.width().unwrap_or(0);
        }
    }
    out
}

fn pad_right(text: &str, width: usize) -> String {
    let current = display_width(text);
    if current >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - current))
    }
}

fn truncate_with_ellipsis(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let target = width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let char_width = ch.width().unwrap_or(0);
        if used + char_width > target {
            break;
        }
        out.push(ch);
        used += char_width;
    }
    out.push('…');
    out
}

fn fit_widths(natural: &[usize], available: usize) -> Vec<usize> {
    let count = natural.len();
    if count == 0 {
        return Vec::new();
    }
    let minimum = 1usize;
    if available <= count * minimum {
        return vec![minimum; count];
    }
    let max_natural = natural
        .iter()
        .copied()
        .max()
        .unwrap_or(minimum)
        .max(minimum);
    let mut low = minimum;
    let mut high = max_natural;
    while low < high {
        let mid = (low + high).div_ceil(2);
        let total: usize = natural.iter().map(|width| (*width).min(mid)).sum();
        if total <= available {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut widths = natural
        .iter()
        .map(|width| (*width).min(low).max(minimum))
        .collect::<Vec<_>>();
    let mut remaining = available.saturating_sub(widths.iter().sum::<usize>());
    for index in 0..count {
        if remaining == 0 {
            break;
        }
        if widths[index] < natural[index].max(minimum) {
            widths[index] += 1;
            remaining -= 1;
        }
    }
    widths
}

/// Renders an interactive Unicode table clipped to `width` columns.
pub(super) fn render_interactive_table(
    out: &OutputWriter,
    headers: &[&str],
    rows: &[Vec<TableCell>],
    width: usize,
) -> RenderedTable {
    if headers.is_empty() {
        return RenderedTable {
            text: String::new(),
            truncated: false,
        };
    }
    if width < 5 {
        let note = truncate_with_ellipsis("…", width);
        return RenderedTable {
            text: format!("{note}\n"),
            truncated: true,
        };
    }
    let headers = headers
        .iter()
        .map(|header| expand_tabs(&sanitize_terminal_text(header, true)))
        .collect::<Vec<_>>();
    let sanitized_rows = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| TableCell {
                    text: expand_tabs(&sanitize_terminal_text(&cell.text, true)),
                    null: cell.null,
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let natural = (0..headers.len())
        .map(|index| {
            let header_width = headers[index].width();
            sanitized_rows
                .iter()
                .map(|row| row.get(index).map(|cell| cell.text.width()).unwrap_or(0))
                .fold(header_width, usize::max)
        })
        .collect::<Vec<_>>();
    let total_columns = headers.len();
    let mut column_count = total_columns;
    while column_count > 1 && width < column_count * 4 + 1 {
        column_count -= 1;
    }
    let dropped_columns = total_columns - column_count;
    let headers = &headers[..column_count];
    let natural = &natural[..column_count];
    let available = width.saturating_sub(column_count * 3 + 1);
    let widths = fit_widths(natural, available);
    let mut truncated = dropped_columns > 0;
    let mut out_text = String::new();

    let border = |left: char, mid: char, right: char| -> String {
        let mut line = String::new();
        line.push(left);
        for (index, column_width) in widths.iter().enumerate() {
            if index > 0 {
                line.push(mid);
            }
            for _ in 0..(*column_width + 2) {
                line.push('─');
            }
        }
        line.push(right);
        line.push('\n');
        line
    };

    out_text.push_str(&border('┌', '┬', '┐'));
    out_text.push('│');
    for (index, header) in headers.iter().enumerate() {
        let fitted = truncate_with_ellipsis(header, widths[index]);
        if fitted != *header {
            truncated = true;
        }
        let padded = pad_right(&fitted, widths[index]);
        let styled = out.style_stdout(StyleRole::Heading, &padded);
        let _ = write!(out_text, " {styled} │");
    }
    out_text.push('\n');
    if !sanitized_rows.is_empty() {
        out_text.push_str(&border('├', '┼', '┤'));
        for row in &sanitized_rows {
            out_text.push('│');
            for (index, column_width) in widths.iter().enumerate() {
                let (cell, is_null) = row
                    .get(index)
                    .map(|cell| (cell.text.as_str(), cell.null))
                    .unwrap_or(("", false));
                let fitted = truncate_with_ellipsis(cell, *column_width);
                if fitted != cell {
                    truncated = true;
                }
                let padded = pad_right(&fitted, *column_width);
                let styled = if is_null {
                    apply_dim(out, &padded)
                } else {
                    padded
                };
                let _ = write!(out_text, " {styled} │");
            }
            out_text.push('\n');
        }
    }
    out_text.push_str(&border('└', '┴', '┘'));
    if dropped_columns > 0 {
        let note = format!("… {dropped_columns} more columns");
        let note = truncate_with_ellipsis(&note, width);
        out_text.push_str(&apply_dim(out, &note));
        out_text.push('\n');
    }
    if truncated {
        let hint = truncate_with_ellipsis("cells truncated; use :format json or :export", width);
        out_text.push_str(&apply_dim(out, &hint));
        out_text.push('\n');
    }
    RenderedTable {
        text: out_text,
        truncated,
    }
}

fn apply_dim(out: &OutputWriter, text: &str) -> String {
    out.style_stdout(StyleRole::Dim, text)
}
