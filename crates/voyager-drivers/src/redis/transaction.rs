//! FalkorDB Cypher parameter literal formatting.

use std::collections::HashMap;

use crate::error::{NetError, Result};
use crate::params::{
    ParamValue, format_datetime_iso, format_iso_date, format_iso_duration, format_iso_time,
    parse_decimal_f64,
};

/// Helper function to determine if a string is a plain Cypher identifier
/// (starts with an ASCII letter or underscore, followed by ASCII alphanumeric or underscore).
fn is_plain_identifier(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Renders a map key or parameter name for FalkorDB Cypher syntax.
///
/// Plain identifiers are emitted unquoted. Non-plain identifiers are quoted in backticks.
/// Keys containing backticks or null bytes are rejected with an error, as FalkorDB parameter
/// parsing cannot escape backticks within backticked identifier tokens.
fn render_identifier_or_key(key: &str, out: &mut String) -> Result<()> {
    if key.contains('`') {
        return Err(NetError::ExecutionError(format!(
            "FalkorDB Cypher parameter key cannot contain backticks: {key:?}"
        )));
    }
    if key.contains('\0') {
        return Err(NetError::ExecutionError(
            "FalkorDB Cypher parameter key cannot contain null bytes".to_string(),
        ));
    }
    if is_plain_identifier(key) {
        out.push_str(key);
    } else {
        out.push('`');
        out.push_str(key);
        out.push('`');
    }
    Ok(())
}

/// Maximum recursion depth allowed when rendering Cypher parameter literals.
const MAX_NESTING_DEPTH: usize = 64;

/// Helper to emit a double-quoted Cypher string literal with backslash escaping.
fn push_cypher_string(s: &str, out: &mut String) -> Result<()> {
    if s.contains('\0') {
        return Err(NetError::ExecutionError(
            "FalkorDB Cypher string parameter cannot contain null bytes".to_string(),
        ));
    }
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(())
}

/// Recursively renders a JSON value as a Cypher literal for FalkorDB's `CYPHER name=value` prefix.
fn render_json_cypher_literal(
    val: &serde_json::Value,
    out: &mut String,
    depth: usize,
) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(NetError::ProtocolError(format!(
            "FalkorDB Cypher parameter exceeded maximum nesting depth of {MAX_NESTING_DEPTH}"
        )));
    }
    match val {
        serde_json::Value::Null => {
            out.push_str("null");
            Ok(())
        }
        serde_json::Value::Bool(b) => {
            out.push_str(if *b { "true" } else { "false" });
            Ok(())
        }
        serde_json::Value::Number(n) => {
            out.push_str(&n.to_string());
            Ok(())
        }
        serde_json::Value::String(s) => push_cypher_string(s, out),
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render_json_cypher_literal(item, out, depth + 1)?;
            }
            out.push(']');
            Ok(())
        }
        serde_json::Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (i, (key, value)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render_identifier_or_key(key, out)?;
                out.push_str(": ");
                render_json_cypher_literal(value, out, depth + 1)?;
            }
            out.push('}');
            Ok(())
        }
    }
}

/// Appends a finite `f64` as a FalkorDB Cypher float literal.
///
/// Integral values keep a trailing `.0` so Cypher does not parse them as integers.
fn push_falkor_float(out: &mut String, value: f64) {
    let s = value.to_string();
    out.push_str(&s);
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        out.push_str(".0");
    }
}

/// Recursively renders a typed [`ParamValue`] as a Cypher literal for FalkorDB's `CYPHER name=value` prefix.
///
/// Matches [`FalkorDBBridge`]'s `_adapt_falkordb_value` for temporal types (ISO strings) and
/// decimals (numeric literals when finite).
fn render_cypher_literal(val: &ParamValue, out: &mut String, depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(NetError::ProtocolError(format!(
            "FalkorDB Cypher parameter exceeded maximum nesting depth of {MAX_NESTING_DEPTH}"
        )));
    }
    match val {
        ParamValue::Json(v) => render_json_cypher_literal(v, out, depth),
        ParamValue::Jsonb(inner) => render_cypher_literal(inner, out, depth + 1),
        ParamValue::Float(f) => {
            if f.is_finite() {
                push_falkor_float(out, *f);
                Ok(())
            } else {
                Err(NetError::ExecutionError(
                    "FalkorDB Cypher parameter header does not support NaN or Infinity float literals"
                        .to_string(),
                ))
            }
        }
        ParamValue::Bytes(_) => Err(NetError::ExecutionError(
            "FalkorDB Cypher does not support binary bytes parameters".to_string(),
        )),
        ParamValue::Date { year, month, day } => {
            push_cypher_string(&format_iso_date(*year, *month, *day), out)
        }
        ParamValue::Time {
            hour,
            minute,
            second,
            nanosecond,
            tz_offset_seconds,
        } => push_cypher_string(
            &format_iso_time(*hour, *minute, *second, *nanosecond, *tz_offset_seconds),
            out,
        ),
        ParamValue::LocalDateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            nanosecond,
        } => {
            let text = format!(
                "{}T{}",
                format_iso_date(*year, *month, *day),
                format_iso_time(*hour, *minute, *second, *nanosecond, None)
            );
            push_cypher_string(&text, out)
        }
        ParamValue::DateTime {
            utc_seconds,
            nanosecond,
            tz,
        } => {
            let text = format_datetime_iso(*utc_seconds, *nanosecond, Some(tz.offset_seconds()));
            push_cypher_string(&text, out)
        }
        ParamValue::Duration {
            months,
            days,
            seconds,
            nanoseconds,
        } => {
            let text = format_iso_duration(*months, *days, *seconds, *nanoseconds);
            push_cypher_string(&text, out)
        }
        ParamValue::Uuid(s) => push_cypher_string(s, out),
        ParamValue::Decimal(s) => {
            let f = parse_decimal_f64(s).ok_or_else(|| {
                NetError::ExecutionError(format!("Invalid decimal parameter literal: {s:?}"))
            })?;
            render_cypher_literal(&ParamValue::Float(f), out, depth)
        }
        ParamValue::Point2D { srid, x, y } => {
            if !x.is_finite() || !y.is_finite() {
                return Err(NetError::ExecutionError(
                    "FalkorDB Cypher point coordinates must be finite".to_string(),
                ));
            }
            if *srid == 4326 {
                out.push_str("{latitude: ");
                push_falkor_float(out, *y);
                out.push_str(", longitude: ");
                push_falkor_float(out, *x);
                out.push('}');
            } else {
                out.push_str("{srid: ");
                out.push_str(&srid.to_string());
                out.push_str(", x: ");
                push_falkor_float(out, *x);
                out.push_str(", y: ");
                push_falkor_float(out, *y);
                out.push('}');
            }
            Ok(())
        }
        ParamValue::Point3D { srid, x, y, z } => {
            if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                return Err(NetError::ExecutionError(
                    "FalkorDB Cypher point coordinates must be finite".to_string(),
                ));
            }
            if *srid == 4979 {
                out.push_str("{latitude: ");
                push_falkor_float(out, *y);
                out.push_str(", longitude: ");
                push_falkor_float(out, *x);
                out.push_str(", height: ");
                push_falkor_float(out, *z);
                out.push('}');
            } else {
                out.push_str("{srid: ");
                out.push_str(&srid.to_string());
                out.push_str(", x: ");
                push_falkor_float(out, *x);
                out.push_str(", y: ");
                push_falkor_float(out, *y);
                out.push_str(", z: ");
                push_falkor_float(out, *z);
                out.push('}');
            }
            Ok(())
        }
        ParamValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render_cypher_literal(item, out, depth + 1)?;
            }
            out.push(']');
            Ok(())
        }
        ParamValue::Map(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &ParamValue)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (i, (key, value)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render_identifier_or_key(key, out)?;
                out.push_str(": ");
                render_cypher_literal(value, out, depth + 1)?;
            }
            out.push('}');
            Ok(())
        }
    }
}

/// Helper function to prefix a Cypher query with parameters in FalkorDB's native syntax.
pub fn format_cypher_with_params(
    query: &str,
    params: &HashMap<String, ParamValue>,
) -> Result<String> {
    if params.is_empty() {
        return Ok(query.to_string());
    }

    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();

    let mut parts = Vec::with_capacity(params.len());
    for k in keys {
        let param_name = k.strip_prefix('$').unwrap_or(k);
        if !is_plain_identifier(param_name) {
            return Err(NetError::ExecutionError(format!(
                "Invalid FalkorDB Cypher parameter name: {param_name:?}"
            )));
        }
        let mut val_buf = String::new();
        render_cypher_literal(&params[k], &mut val_buf, 0)?;
        parts.push(format!("{param_name}={val_buf}"));
    }

    Ok(format!("CYPHER {} {}", parts.join(" "), query))
}
