//! Interactive table rendering for the shell.
//!
//! These helpers are only used when the shell is attached to a colour-capable
//! terminal. Non-TTY, `NO_COLOR` and `:export` keep the shared renderer from
//! `output.rs`/`exec_cmd.rs` unchanged; `voyager exec` reuses the shared
//! width-fitting helpers from `table_fit.rs`.

use std::fmt::Write as _;

use unicode_width::UnicodeWidthStr as _;
use voyager_drivers::ResultValue;
use voyager_drivers::introspect::{
    ConstraintEntry, EntityKind, GraphSchema, IndexEntry, PropertyEntry,
};
use voyager_drivers::value::{
    Point2D, Point3D, ResultMap, ResultNode, ResultPath, ResultRelationship,
};

pub(super) use crate::column_types::{ColumnType, derive_column_types};
use crate::exec_cmd::cell_text;
use crate::output::{OutputWriter, StyleRole, sanitize_terminal_text};
use crate::schema_format;
pub(super) use crate::table_fit::terminal_width;
use crate::table_fit::{expand_tabs, fit_widths, pad_left, pad_right, truncate_with_ellipsis};

/// Whether the enhanced interactive table treatment applies.
pub(super) fn interactive_table_enabled(out: &OutputWriter) -> bool {
    out.settings().stdout_tty && out.settings().stdout_color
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
        ResultValue::Path(path) => TableCell::plain(compact_path(path)),
        ResultValue::Bytes(bytes) => TableCell::plain(compact_bytes(bytes)),
        ResultValue::Point2D(point) => TableCell::plain(compact_point2d(point)),
        ResultValue::Point3D(point) => TableCell::plain(compact_point3d(point)),
        ResultValue::List(items) => TableCell::plain(compact_list(items)),
        ResultValue::Map(map) => TableCell::plain(compact_map(map)),
        other => TableCell::plain(cell_text(other, "NULL")),
    }
}

const MAX_COMPACT_ENTRIES: usize = 5;
const COMPACT_BYTES_SHOWN: usize = 4;
const IDENTIFYING_PROPERTY_KEYS: [&str; 5] = ["name", "title", "id", "key", "email"];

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
    out.push_str(&compact_properties(&node.properties, true));
    out.push(')');
    out
}

/// Formats a relationship compactly for a table cell.
pub(super) fn compact_relationship(relationship: &ResultRelationship) -> String {
    let mut out = String::from("[:");
    out.push_str(&relationship.rel_type);
    out.push_str(&compact_properties(&relationship.properties, false));
    out.push(']');
    out
}

fn compact_properties(properties: &ResultMap, prefer_identifying: bool) -> String {
    if properties.is_empty() {
        return String::new();
    }
    let selected = if prefer_identifying {
        IDENTIFYING_PROPERTY_KEYS
            .iter()
            .find_map(|preferred| {
                properties
                    .iter()
                    .find(|entry| entry.0.eq_ignore_ascii_case(preferred))
            })
            .or_else(|| properties.iter().next())
    } else {
        properties.iter().next()
    };
    let Some((key, value)) = selected else {
        return String::new();
    };
    let suffix = if properties.len() > 1 { ", …" } else { "" };
    format!(
        " {{{}: {}{suffix}}}",
        compact_map_key(key.as_ref()),
        compact_value(value)
    )
}

fn compact_map_key(key: &str) -> String {
    if is_plain_identifier(key) {
        key.to_string()
    } else {
        json_quoted_string(key)
    }
}

fn is_plain_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_alphabetic()) && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
}

fn json_quoted_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| format!("\"{text}\""))
}

fn compact_value(value: &ResultValue) -> String {
    match value {
        ResultValue::Null => "null".to_string(),
        ResultValue::Str(text) => json_quoted_string(text),
        ResultValue::Node(node) => compact_node(node),
        ResultValue::Relationship(relationship) => compact_relationship(relationship),
        ResultValue::Path(path) => compact_path(path),
        ResultValue::Bytes(bytes) => compact_bytes(bytes),
        ResultValue::Point2D(point) => compact_point2d(point),
        ResultValue::Point3D(point) => compact_point3d(point),
        ResultValue::List(items) => compact_list(items),
        ResultValue::Map(map) => compact_map(map),
        ResultValue::Json(raw) => raw.to_string(),
        other => cell_text(other, "null"),
    }
}

fn compact_list(items: &[ResultValue]) -> String {
    let shown = items.len().min(MAX_COMPACT_ENTRIES);
    let mut parts = items
        .iter()
        .take(shown)
        .map(compact_value)
        .collect::<Vec<_>>();
    if items.len() > shown {
        parts.push(format!("… (+{})", items.len() - shown));
    }
    format!("[{}]", parts.join(", "))
}

fn compact_map(map: &ResultMap) -> String {
    let shown = map.len().min(MAX_COMPACT_ENTRIES);
    let mut parts = Vec::with_capacity(shown + 1);
    for (key, value) in map.iter().take(shown) {
        parts.push(format!(
            "{}: {}",
            compact_map_key(key.as_ref()),
            compact_value(value)
        ));
    }
    if map.len() > shown {
        parts.push(format!("… (+{})", map.len() - shown));
    }
    format!("{{{}}}", parts.join(", "))
}

fn compact_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "<0 bytes>".to_string();
    }
    let shown = bytes.len().min(COMPACT_BYTES_SHOWN);
    let mut out = format!("<{} bytes: ", bytes.len());
    for byte in &bytes[..shown] {
        let _ = write!(out, "{byte:02x}");
    }
    if bytes.len() > shown {
        out.push('…');
    }
    out.push('>');
    out
}

fn compact_float(number: f64) -> String {
    cell_text(&ResultValue::Float(number), "null")
}

fn compact_point2d(point: &Point2D) -> String {
    format!(
        "point(x: {}, y: {}, srid: {})",
        compact_float(point.x),
        compact_float(point.y),
        point.srid
    )
}

fn compact_point3d(point: &Point3D) -> String {
    format!(
        "point(x: {}, y: {}, z: {}, srid: {})",
        compact_float(point.x),
        compact_float(point.y),
        compact_float(point.z),
        point.srid
    )
}

fn compact_path(path: &ResultPath) -> String {
    if path.nodes.is_empty() {
        if path.relationships.is_empty() {
            return "()".to_string();
        }
        return cell_text(&ResultValue::Path(Box::new(path.clone())), "NULL");
    }
    if path.nodes.len() == 1 && path.relationships.is_empty() {
        return compact_node(&path.nodes[0]);
    }
    if path.relationships.len() + 1 != path.nodes.len() {
        return cell_text(&ResultValue::Path(Box::new(path.clone())), "NULL");
    }
    let rel_count = path.relationships.len();
    let mut out = String::from(&compact_node(&path.nodes[0]));
    if rel_count <= 2 {
        for (index, relationship) in path.relationships.iter().enumerate() {
            out.push_str(&path_connector(
                relationship,
                &path.nodes[index],
                &path.nodes[index + 1],
            ));
            out.push_str(&compact_node(&path.nodes[index + 1]));
        }
        return out;
    }
    let first = &path.relationships[0];
    let last = &path.relationships[rel_count - 1];
    out.push_str(&path_connector(first, &path.nodes[0], &path.nodes[1]));
    let omitted = rel_count - 2;
    let hop_label = if omitted == 1 { "hop" } else { "hops" };
    let _ = write!(out, "…(+{omitted} {hop_label})…");
    out.push_str(&path_connector(
        last,
        &path.nodes[rel_count - 1],
        &path.nodes[rel_count],
    ));
    out.push_str(&compact_node(&path.nodes[rel_count]));
    out
}

fn path_connector(
    relationship: &ResultRelationship,
    left: &ResultNode,
    right: &ResultNode,
) -> String {
    let bracket = compact_relationship(relationship);
    if relationship.start_node_id == left.id && relationship.end_node_id == right.id {
        format!("-{bracket}->")
    } else if relationship.end_node_id == left.id && relationship.start_node_id == right.id {
        format!("<-{bracket}-")
    } else {
        format!("-{bracket}-")
    }
}

/// Describes one node label from the cached schema.
pub(super) fn describe_label(schema: &GraphSchema, name: &str) -> Option<String> {
    let node = schema
        .nodes
        .iter()
        .find(|node| node.name == name || node.labels.iter().any(|label| label == name))?;
    let owner = if node.name == name {
        node.name.as_str()
    } else {
        name
    };
    let properties = node.properties.values().collect::<Vec<_>>();
    let constraints = schema
        .constraints
        .iter()
        .filter(|constraint| {
            constraint.entity == EntityKind::Node && constraint.label_or_type == owner
        })
        .collect::<Vec<_>>();
    let indexes = schema
        .indexes
        .iter()
        .filter(|index| {
            index.entity == EntityKind::Node
                && index.labels_or_types.iter().any(|label| label == owner)
        })
        .collect::<Vec<_>>();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "label {owner} ({}, {}, {})",
        describe_count(properties.len(), "property", "properties"),
        describe_count(constraints.len(), "constraint", "constraints"),
        describe_count(indexes.len(), "index", "indexes")
    );
    push_property_section(&mut out, &properties);
    push_constraint_section(&mut out, &constraints);
    push_index_section(&mut out, &indexes);
    Some(out)
}

/// Describes one relationship type from the cached schema.
pub(super) fn describe_relationship(schema: &GraphSchema, rel_type: &str) -> Option<String> {
    let relationship = schema
        .relationships
        .iter()
        .find(|relationship| relationship.type_name == rel_type || relationship.name == rel_type)?;
    let owner = if relationship.type_name == rel_type {
        relationship.type_name.as_str()
    } else {
        relationship.name.as_str()
    };
    let properties = relationship.properties.values().collect::<Vec<_>>();
    let constraints = schema
        .constraints
        .iter()
        .filter(|constraint| {
            constraint.entity == EntityKind::Relationship && constraint.label_or_type == owner
        })
        .collect::<Vec<_>>();
    let indexes = schema
        .indexes
        .iter()
        .filter(|index| {
            index.entity == EntityKind::Relationship
                && index.labels_or_types.iter().any(|label| label == owner)
        })
        .collect::<Vec<_>>();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "relationship type {owner} ({}, {}, {})",
        describe_count(properties.len(), "property", "properties"),
        describe_count(constraints.len(), "constraint", "constraints"),
        describe_count(indexes.len(), "index", "indexes")
    );
    let side = |labels: &[String]| {
        if labels.is_empty() {
            "()".to_string()
        } else {
            format!("(:{})", labels.join("|"))
        }
    };
    if relationship.directed {
        let _ = writeln!(
            out,
            "endpoints: {}-[:{}]->{}",
            side(&relationship.source_labels),
            owner,
            side(&relationship.target_labels)
        );
    } else {
        let _ = writeln!(
            out,
            "endpoints: {}-[:{}]-{}",
            side(&relationship.source_labels),
            owner,
            side(&relationship.target_labels)
        );
    }
    push_property_section(&mut out, &properties);
    push_constraint_section(&mut out, &constraints);
    push_index_section(&mut out, &indexes);
    Some(out)
}

fn describe_count(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn push_property_section(out: &mut String, properties: &[&PropertyEntry]) {
    let _ = writeln!(out, "properties ({}):", properties.len());
    if properties.is_empty() {
        out.push_str("  none\n");
        return;
    }
    for property in properties {
        let _ = writeln!(out, "{}", schema_format::property_line(property, "  "));
    }
}

fn push_constraint_section(out: &mut String, constraints: &[&ConstraintEntry]) {
    let _ = writeln!(out, "constraints ({}):", constraints.len());
    if constraints.is_empty() {
        out.push_str("  none\n");
        return;
    }
    for constraint in constraints {
        let _ = writeln!(out, "{}", schema_format::constraint_line(constraint));
    }
}

fn push_index_section(out: &mut String, indexes: &[&IndexEntry]) {
    let _ = writeln!(out, "indexes ({}):", indexes.len());
    if indexes.is_empty() {
        out.push_str("  none\n");
        return;
    }
    for index in indexes {
        let _ = writeln!(out, "{}", schema_format::index_line(index));
    }
}

/// Renders an interactive Unicode table clipped to `width` columns.
pub(super) fn render_interactive_table(
    out: &OutputWriter,
    headers: &[&str],
    rows: &[Vec<TableCell>],
    width: usize,
) -> RenderedTable {
    render_interactive_table_impl(out, headers, None, rows, width)
}

/// Renders an interactive Unicode table with a dimmed datatype row and numeric alignment.
pub(super) fn render_interactive_table_with_types(
    out: &OutputWriter,
    headers: &[&str],
    types: &[ColumnType],
    rows: &[Vec<TableCell>],
    width: usize,
) -> RenderedTable {
    render_interactive_table_impl(out, headers, Some(types), rows, width)
}

fn render_interactive_table_impl(
    out: &OutputWriter,
    headers: &[&str],
    types: Option<&[ColumnType]>,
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
    let base_natural = (0..headers.len())
        .map(|index| {
            let header_width = headers[index].width();
            sanitized_rows
                .iter()
                .map(|row| row.get(index).map(|cell| cell.text.width()).unwrap_or(0))
                .fold(header_width, usize::max)
        })
        .collect::<Vec<_>>();
    let total_columns = headers.len();
    let type_labels = types.map(|types| {
        let mut full = Vec::with_capacity(total_columns);
        let mut short = Vec::with_capacity(total_columns);
        for index in 0..total_columns {
            let kind = types.get(index).cloned().unwrap_or(ColumnType::Unknown);
            full.push(expand_tabs(&sanitize_terminal_text(&kind.label(), true)));
            short.push(expand_tabs(&sanitize_terminal_text(
                &kind.abbreviated(),
                true,
            )));
        }
        (full, short)
    });
    let mut column_count = total_columns;
    while column_count > 1 {
        let minimum_cells = match &type_labels {
            Some((full, _)) => full[..column_count]
                .iter()
                .map(|label| label.width().max(1))
                .sum(),
            None => column_count,
        };
        if width > minimum_cells + column_count * 3 {
            break;
        }
        column_count -= 1;
    }
    let dropped_columns = total_columns - column_count;
    let headers = &headers[..column_count];
    let base_natural = &base_natural[..column_count];
    let available = width.saturating_sub(column_count * 3 + 1);
    let mut natural = base_natural.to_vec();
    let mut labels: Vec<String> = Vec::new();
    if let Some((full, short)) = type_labels {
        let full = full[..column_count].to_vec();
        let short = short[..column_count].to_vec();
        for (index, label) in full.iter().enumerate() {
            natural[index] = natural[index].max(label.width());
        }
        let initial_widths = fit_widths(&natural, available);
        labels = full;
        for index in 0..labels.len() {
            if initial_widths[index] < labels[index].width()
                && short[index].width() < labels[index].width()
            {
                labels[index] = short[index].clone();
                natural[index] = base_natural[index].max(labels[index].width());
            }
        }
    }
    let widths = fit_widths(&natural, available);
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
    if !labels.is_empty() {
        out_text.push('│');
        for (index, label) in labels.iter().enumerate() {
            let fitted = truncate_with_ellipsis(label, widths[index]);
            if fitted != *label {
                truncated = true;
            }
            let padded = pad_right(&fitted, widths[index]);
            let styled = apply_dim(out, &padded);
            let _ = write!(out_text, " {styled} │");
        }
        out_text.push('\n');
    }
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
                let align_right = types
                    .and_then(|types| types.get(index))
                    .is_some_and(ColumnType::is_right_aligned);
                let padded = if align_right {
                    pad_left(&fitted, *column_width)
                } else {
                    pad_right(&fitted, *column_width)
                };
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

/// Minimum columns kept for the value when the column label stays on the same line.
const MIN_INLINE_VALUE_WIDTH: usize = 4;

/// Renders each row as a vertical record block clipped to `width` columns.
pub(super) fn render_expanded_records(
    out: &OutputWriter,
    headers: &[&str],
    types: Option<&[ColumnType]>,
    rows: &[Vec<TableCell>],
    width: usize,
) -> String {
    if headers.is_empty() || rows.is_empty() {
        return String::new();
    }
    let width = width.max(1);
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
    let name_width = headers
        .iter()
        .map(|header| header.width())
        .max()
        .unwrap_or(0);
    let type_labels = types.map(|types| {
        (0..headers.len())
            .map(|index| {
                let label = types
                    .get(index)
                    .cloned()
                    .unwrap_or(ColumnType::Unknown)
                    .label();
                expand_tabs(&sanitize_terminal_text(&label, true))
            })
            .collect::<Vec<_>>()
    });
    let type_width = type_labels.as_ref().map_or(0, |labels| {
        labels
            .iter()
            .map(|label| format!("({label})").width())
            .max()
            .unwrap_or(0)
    });
    let mut out_text = String::new();
    for (row_index, row) in sanitized_rows.iter().enumerate() {
        let title = format!("─[ RECORD {} ]", row_index + 1);
        if title.width() < width {
            out_text.push_str(&title);
            out_text.push_str(&"─".repeat(width - title.width()));
        } else {
            out_text.push_str(&truncate_with_ellipsis(&title, width));
        }
        out_text.push('\n');
        for (column, header) in headers.iter().enumerate() {
            let empty = TableCell::plain(String::new());
            let cell = row.get(column).unwrap_or(&empty);
            let name_padded = pad_right(header, name_width);
            if let Some(labels) = &type_labels {
                let type_token = format!("({})", labels[column]);
                let type_padded = pad_right(&type_token, type_width);
                let prefix_width = name_width + 1 + type_width + 3;
                if prefix_width + MIN_INLINE_VALUE_WIDTH > width {
                    let plain_prefix = format!("{name_padded} {type_padded}");
                    out_text.push_str(&truncate_with_ellipsis(plain_prefix.trim_end(), width));
                    out_text.push('\n');
                    push_stacked_expanded_value(out, &mut out_text, cell, width);
                    continue;
                }
                out_text.push_str(&name_padded);
                out_text.push(' ');
                out_text.push_str(&out.style_stdout(StyleRole::Dim, &type_padded));
                out_text.push_str(" │ ");
                let available = width - prefix_width;
                push_expanded_value(out, &mut out_text, cell, available);
                out_text.push('\n');
            } else {
                let prefix_width = name_width + 3;
                if prefix_width + MIN_INLINE_VALUE_WIDTH > width {
                    out_text.push_str(&truncate_with_ellipsis(name_padded.trim_end(), width));
                    out_text.push('\n');
                    push_stacked_expanded_value(out, &mut out_text, cell, width);
                    continue;
                }
                out_text.push_str(&name_padded);
                out_text.push_str(" │ ");
                let available = width - prefix_width;
                push_expanded_value(out, &mut out_text, cell, available);
                out_text.push('\n');
            }
        }
    }
    out_text
}

fn push_expanded_value(out: &OutputWriter, out_text: &mut String, cell: &TableCell, width: usize) {
    let value = truncate_with_ellipsis(&cell.text, width);
    if cell.null {
        out_text.push_str(&apply_dim(out, &value));
    } else {
        out_text.push_str(&value);
    }
}

fn push_stacked_expanded_value(
    out: &OutputWriter,
    out_text: &mut String,
    cell: &TableCell,
    width: usize,
) {
    let indent = if width > 2 { "  " } else { "" };
    out_text.push_str(indent);
    push_expanded_value(out, out_text, cell, width - indent.width());
    out_text.push('\n');
}
