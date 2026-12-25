//! PostgreSQL / Apache AGE parameter binding preparation.
//!
//! The native client must never splice parameter values into SQL text. This
//! module rewrites statement placeholders into PostgreSQL extended-protocol
//! positional placeholders and encodes each value for `Bind` (text format).
//!
//! Two placeholder styles are supported:
//!
//! * Apache AGE compiled statements keep a single driver `%s` placeholder for
//!   the agtype parameter map outside their `$$ ... $$` Cypher body. It becomes
//!   `$1` and the entire parameter map is bound as one JSON text value.
//! * Everything else uses the compiled `$name` placeholders (`$__v0`, `$batch`,
//!   ...). They become `$1`, `$2`, ... in order of first appearance. Repeated
//!   names reuse the same positional placeholder.
//!
//! Scanning skips PostgreSQL string literals, quoted identifiers, dollar-quoted
//! bodies (`$$ ... $$`), and comments, so `%s` and `$name` text inside a Cypher
//! body is left untouched.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, Token, TokenKind, pg_params};

use crate::error::{NetError, Result};
use crate::params::{ParamValue, format_datetime_iso, format_iso_date, format_iso_time};

const MAX_NESTING_DEPTH: usize = 64;

/// Placeholder convention detected in a compiled statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterPlaceholderStyle {
    /// No parameters were bound.
    None,
    /// Apache AGE `%s` placeholder for the agtype parameter map.
    AgeParameterMap,
    /// Named `$name` placeholders bound positionally.
    Named,
}

/// A statement ready for a PostgreSQL extended-query `Parse` / `Bind` cycle.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedPostgresStatement {
    /// SQL text with placeholders rewritten to `$1`, `$2`, ...
    pub statement: String,
    /// Parameter type OIDs supplied to `Parse` (0 lets the server infer).
    pub parameter_oids: Vec<i32>,
    /// Text-format parameter values supplied to `Bind` (`None` is SQL NULL).
    pub parameter_values: Vec<Option<Vec<u8>>>,
    /// Placeholder convention that was detected.
    pub placeholder_style: ParameterPlaceholderStyle,
}

impl PreparedPostgresStatement {
    /// Returns `true` when at least one parameter must be sent through `Bind`.
    pub fn is_parameterized(&self) -> bool {
        !self.parameter_values.is_empty()
    }
}

fn unparameterized(statement: &str) -> PreparedPostgresStatement {
    PreparedPostgresStatement {
        statement: statement.to_string(),
        parameter_oids: Vec::new(),
        parameter_values: Vec::new(),
        placeholder_style: ParameterPlaceholderStyle::None,
    }
}

/// Prepares a PostgreSQL / Apache AGE statement for the extended query protocol.
///
/// The returned SQL text never contains a caller-supplied parameter value.
///
/// This wrapper assumes PostgreSQL's default `standard_conforming_strings = on`.
/// Use [`prepare_postgres_statement_with_scs`] to follow the value the server
/// reported in its `ParameterStatus` messages.
#[inline]
pub fn prepare_postgres_statement(
    query: &str,
    params: &HashMap<String, ParamValue>,
) -> Result<PreparedPostgresStatement> {
    prepare_postgres_statement_with_scs(query, params, true)
}

/// Prepares a PostgreSQL / Apache AGE statement using the server's
/// `standard_conforming_strings` setting.
///
/// The returned SQL text never contains a caller-supplied parameter value.
/// Literals, quoted identifiers, dollar-quoted bodies, and comments are never
/// rewritten, so `%s` and `$name` text inside them is left untouched.
///
/// Extra keys in `params` are ignored for named `$name` statements, as plain
/// PostgreSQL ignores them. Returns
/// [`NetError::InvalidParameterName`] (code `INVALID_INPUT`) when a placeholder
/// in the statement cannot be bound from a named map: a positional `$1`, a
/// referenced `$name` with no entry in `params`, or a referenced name that is not
/// a letter or underscore followed by letters, digits, or underscores. An empty
/// map is still lexed and validated exactly like a non-empty one. The first
/// unterminated token is refused with [`NetError::UnterminatedQueryText`] before
/// any placeholder or Apache AGE validation.
#[inline]
pub fn prepare_postgres_statement_with_scs(
    query: &str,
    params: &HashMap<String, ParamValue>,
    standard_conforming_strings: bool,
) -> Result<PreparedPostgresStatement> {
    let dialect = DialectConfig::sql_postgres_age(standard_conforming_strings);
    let tokens: Vec<Token> = Lexer::new(query, dialect).non_trivia().collect();
    if let Some((kind, offset)) = pg_params::first_lexical_error(&tokens) {
        return Err(NetError::UnterminatedQueryText(
            pg_params::unterminated_message(kind, offset),
        ));
    }
    let shape = pg_params::age_call_shape(&tokens, query);
    if shape.age_call && shape.placeholders > 0 {
        validate_age_placeholders(&tokens, query, params)?;
        let rewritten = rewrite_age_parameter_placeholders(query, &tokens);
        return Ok(PreparedPostgresStatement {
            statement: rewritten,
            // OID 0 lets PostgreSQL resolve the third `cypher()` argument to
            // agtype, exactly as the psycopg bridge's unknown text value does.
            parameter_oids: vec![0],
            parameter_values: vec![Some(age_parameter_map(params)?)],
            placeholder_style: ParameterPlaceholderStyle::AgeParameterMap,
        });
    }
    if shape.unsupported_call && shape.placeholders > 0 {
        return Err(NetError::InvalidParameterName(
            pg_params::unsupported_age_call_message(),
        ));
    }

    let (statement, bound) = rewrite_named_placeholders(query, params, &tokens)?;
    if bound.is_empty() {
        return Ok(unparameterized(query));
    }

    let (parameter_values, parameter_oids) = bound.into_iter().unzip();
    Ok(PreparedPostgresStatement {
        statement,
        parameter_oids,
        parameter_values,
        placeholder_style: ParameterPlaceholderStyle::Named,
    })
}

/// Refuses a `$name` or `$1` placeholder that an Apache AGE statement binds
/// outside its dollar-quoted Cypher body, and a `$name` inside the body that the
/// parameter map cannot bind.
fn validate_age_placeholders(
    tokens: &[Token],
    query: &str,
    params: &HashMap<String, ParamValue>,
) -> Result<()> {
    let is_bound = |name: &str| Ok::<bool, core::convert::Infallible>(params.contains_key(name));
    let problem = match pg_params::first_age_placeholder_problem(tokens, query, is_bound) {
        Ok(problem) => problem,
        Err(never) => match never {},
    };
    let problem = match problem {
        Some(problem) => Some(problem),
        // A body cannot reference a name without a `$`; skip the body pass on
        // the common no-parameter path.
        None if query.contains('$') => {
            match pg_params::first_age_body_placeholder_problem(tokens, query, is_bound) {
                Ok(problem) => problem,
                Err(never) => match never {},
            }
        }
        None => None,
    };
    match problem {
        Some(problem) => Err(NetError::InvalidParameterName(problem.message())),
        None => Ok(()),
    }
}

/// PostgreSQL type OID constants needed to type parameter values.
mod parameter_oids {
    pub(super) const BOOL: i32 = 16;
    pub(super) const BYTEA: i32 = 17;
    pub(super) const INT8: i32 = 20;
    pub(super) const FLOAT8: i32 = 701;
    pub(super) const DATE: i32 = 1082;
    pub(super) const TIME: i32 = 1083;
    pub(super) const TIMESTAMP: i32 = 1114;
    pub(super) const TIMESTAMPTZ: i32 = 1184;
    pub(super) const INTERVAL: i32 = 1186;
    pub(super) const TIMETZ: i32 = 1266;
    pub(super) const NUMERIC: i32 = 1700;
    pub(super) const UUID: i32 = 2950;
    pub(super) const JSONB: i32 = 3802;

    pub(super) const BOOL_ARRAY: i32 = 1000;
    pub(super) const BYTEA_ARRAY: i32 = 1001;
    pub(super) const INT8_ARRAY: i32 = 1016;
    pub(super) const FLOAT8_ARRAY: i32 = 1022;
    pub(super) const DATE_ARRAY: i32 = 1182;
    pub(super) const TIME_ARRAY: i32 = 1183;
    pub(super) const TIMESTAMP_ARRAY: i32 = 1115;
    pub(super) const TIMESTAMPTZ_ARRAY: i32 = 1185;
    pub(super) const INTERVAL_ARRAY: i32 = 1187;
    pub(super) const TIMETZ_ARRAY: i32 = 1270;
    pub(super) const NUMERIC_ARRAY: i32 = 1231;
    pub(super) const UUID_ARRAY: i32 = 2951;
    pub(super) const JSONB_ARRAY: i32 = 3807;
}

/// Chooses a PostgreSQL type OID for a parameter value.
///
/// `0` means "untyped, let the server infer". Typed values (booleans, numbers,
/// temporal values, UUID, numeric, bytea, and homogeneous arrays of them) carry
/// their PostgreSQL type OID. Genuine strings (`ParamValue::Json(Value::String(_))`),
/// SQL NULL, empty lists, and mixed lists stay untyped (`0`) so the server
/// resolves them from column context; maps are `jsonb` and lists of maps are
/// `jsonb[]`.
fn value_oid(value: &ParamValue) -> i32 {
    match value {
        ParamValue::Json(v) => json_value_oid(v),
        ParamValue::Jsonb(_) | ParamValue::Map(_) => parameter_oids::JSONB,
        ParamValue::List(items) => param_array_oid(items).unwrap_or(0),
        other => scalar_param_oid(other).unwrap_or(0),
    }
}

/// Selects the wire text and type OID for one bound parameter.
///
/// `force_json` is set when the placeholder is followed by an explicit `::json` /
/// `::jsonb` cast. Maps and `Json(...)` wrappers always encode as JSON text with
/// the `jsonb` OID. Lists keep the array behaviour psycopg has: scalar lists are
/// typed PostgreSQL arrays, lists of maps become `jsonb[]` (each map is one JSON
/// element), and nested lists become multidimensional arrays (`{{1,2},{3,4}}`).
/// With an explicit JSON cast (or a `Json(...)` wrapper) every list, including
/// `[]` and `[[]]`, is encoded as one JSON document, so `[]` is never sent as a
/// JSON object.
fn bind_value(value: &ParamValue, force_json: bool) -> Result<BoundParameter> {
    if let ParamValue::Jsonb(inner) = value {
        return Ok((Some(json_param_text(inner)?), parameter_oids::JSONB));
    }
    let force_json =
        force_json && !matches!(value, ParamValue::Json(Value::Null | Value::String(_)));
    if force_json || value_requires_json(value) {
        return Ok((Some(json_param_text(value)?), parameter_oids::JSONB));
    }
    Ok((value_to_text(value)?, value_oid(value)))
}

/// Returns `true` when a value must be encoded as a JSON document rather than a
/// PostgreSQL array/scalar, even without an explicit JSON cast.
fn value_requires_json(value: &ParamValue) -> bool {
    matches!(
        value,
        ParamValue::Jsonb(_) | ParamValue::Map(_) | ParamValue::Json(Value::Object(_))
    )
}

fn json_value_oid(value: &Value) -> i32 {
    match value {
        Value::Null | Value::String(_) | Value::Object(_) => 0,
        Value::Array(items) => json_array_oid(items).unwrap_or(0),
        other => scalar_json_oid(other).unwrap_or(0),
    }
}

fn element_to_array_oid(element: i32) -> i32 {
    use parameter_oids as oid;

    match element {
        oid::BOOL => oid::BOOL_ARRAY,
        oid::BYTEA => oid::BYTEA_ARRAY,
        oid::INT8 => oid::INT8_ARRAY,
        oid::FLOAT8 => oid::FLOAT8_ARRAY,
        oid::DATE => oid::DATE_ARRAY,
        oid::TIME => oid::TIME_ARRAY,
        oid::TIMESTAMP => oid::TIMESTAMP_ARRAY,
        oid::TIMESTAMPTZ => oid::TIMESTAMPTZ_ARRAY,
        oid::INTERVAL => oid::INTERVAL_ARRAY,
        oid::TIMETZ => oid::TIMETZ_ARRAY,
        oid::NUMERIC => oid::NUMERIC_ARRAY,
        oid::UUID => oid::UUID_ARRAY,
        oid::JSONB => oid::JSONB_ARRAY,
        _ => element,
    }
}

/// Chooses the array type OID for a typed list, or `None` when ambiguous.
fn param_array_oid(items: &[ParamValue]) -> Option<i32> {
    let mut element_oid: Option<i32> = None;
    for item in items {
        let candidate = match item {
            ParamValue::Json(Value::Null) => continue,
            ParamValue::List(nested) => base_param_array_element_oid(nested, 1)?,
            ParamValue::Json(Value::Array(nested)) => base_json_array_element_oid(nested, 1)?,
            other => param_element_oid(other)?,
        };
        match element_oid {
            None => element_oid = Some(candidate),
            Some(existing) if existing == candidate => {}
            Some(_) => return None,
        }
    }

    element_oid.map(element_to_array_oid)
}

/// Returns the PostgreSQL element OID for one item of a SQL array.
///
/// Maps and `Json(...)` wrappers are elements of a `jsonb[]` array, matching
/// psycopg's adaptation of a list of dicts.
fn param_element_oid(value: &ParamValue) -> Option<i32> {
    match value {
        ParamValue::Map(_) | ParamValue::Jsonb(_) | ParamValue::Json(Value::Object(_)) => {
            Some(parameter_oids::JSONB)
        }
        other => scalar_param_oid(other),
    }
}

fn base_param_array_element_oid(items: &[ParamValue], depth: usize) -> Option<i32> {
    if depth > MAX_NESTING_DEPTH {
        return None;
    }
    for item in items {
        match item {
            ParamValue::Json(Value::Null) => continue,
            ParamValue::List(nested) => return base_param_array_element_oid(nested, depth + 1),
            ParamValue::Json(Value::Array(nested)) => {
                return base_json_array_element_oid(nested, depth + 1);
            }
            other => return param_element_oid(other),
        }
    }
    None
}

fn scalar_param_oid(value: &ParamValue) -> Option<i32> {
    use parameter_oids as oid;

    match value {
        ParamValue::Json(v) => scalar_json_oid(v),
        ParamValue::Float(_) => Some(oid::FLOAT8),
        ParamValue::Bytes(_) => Some(oid::BYTEA),
        ParamValue::Date { .. } => Some(oid::DATE),
        ParamValue::Time {
            tz_offset_seconds: None,
            ..
        } => Some(oid::TIME),
        ParamValue::Time {
            tz_offset_seconds: Some(_),
            ..
        } => Some(oid::TIMETZ),
        ParamValue::LocalDateTime { .. } => Some(oid::TIMESTAMP),
        ParamValue::DateTime { .. } => Some(oid::TIMESTAMPTZ),
        ParamValue::Duration { .. } => Some(oid::INTERVAL),
        ParamValue::Uuid(_) => Some(oid::UUID),
        ParamValue::Decimal(_) => Some(oid::NUMERIC),
        ParamValue::Point2D { .. } | ParamValue::Point3D { .. } => None,
        ParamValue::List(_) | ParamValue::Map(_) | ParamValue::Jsonb(_) => None,
    }
}

/// Chooses the array type OID for a JSON list, or `None` when ambiguous.
fn json_array_oid(items: &[Value]) -> Option<i32> {
    let mut element_oid: Option<i32> = None;
    for item in items {
        let candidate = match item {
            Value::Null => continue,
            Value::Array(nested) => base_json_array_element_oid(nested, 1)?,
            Value::Object(_) => parameter_oids::JSONB,
            other => scalar_json_oid(other)?,
        };
        match element_oid {
            None => element_oid = Some(candidate),
            Some(existing) if existing == candidate => {}
            Some(_) => return None,
        }
    }

    element_oid.map(element_to_array_oid)
}

/// Returns the scalar element OID nested inside a JSON list.
fn base_json_array_element_oid(items: &[Value], depth: usize) -> Option<i32> {
    if depth > MAX_NESTING_DEPTH {
        return None;
    }
    for item in items {
        match item {
            Value::Null => continue,
            Value::Array(nested) => return base_json_array_element_oid(nested, depth + 1),
            Value::Object(_) => return Some(parameter_oids::JSONB),
            other => return scalar_json_oid(other),
        }
    }
    None
}

/// Returns the PostgreSQL type OID for a non-null scalar JSON value.
fn scalar_json_oid(value: &Value) -> Option<i32> {
    use parameter_oids as oid;

    match value {
        Value::Bool(_) => Some(oid::BOOL),
        Value::Number(number) => {
            if number.as_i64().is_some() || number.as_u64().is_some() {
                Some(oid::INT8)
            } else {
                Some(oid::FLOAT8)
            }
        }
        // Strings and maps keep the whole list untyped (see `value_oid`).
        Value::String(_) | Value::Object(_) | Value::Null | Value::Array(_) => None,
    }
}

/// Serializes the full AGE parameter map into a deterministic JSON object.
fn age_parameter_map(params: &HashMap<String, ParamValue>) -> Result<Vec<u8>> {
    let sorted: BTreeMap<&str, &ParamValue> = params
        .iter()
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    let mut out = String::new();
    out.push('{');
    for (i, (key, value)) in sorted.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(key, &mut out);
        out.push(':');
        write_json_param(value, &mut out, 0)?;
    }
    out.push('}');
    Ok(out.into_bytes())
}

/// Rewrites the AGE `%s` driver placeholder (outside string literals,
/// quoted identifiers, dollar-quoted bodies, and comments) to `$1`.
fn rewrite_age_parameter_placeholders(query: &str, tokens: &[Token]) -> String {
    let mut out = String::with_capacity(query.len());
    let mut copied = 0usize;
    for token in tokens {
        if token.kind == TokenKind::AgeParamPlaceholder {
            out.push_str(&query[copied..token.span.start as usize]);
            out.push_str("$1");
            copied = token.span.end as usize;
        }
    }
    out.push_str(&query[copied..]);
    out
}

/// A bound value and its chosen PostgreSQL type OID (`0` means untyped).
type BoundParameter = (Option<Vec<u8>>, i32);

/// Reconstructs a rewritten statement together with a boundary map back to the
/// original character offsets. `replacements` must be sorted by byte span.
fn rewrite_with_char_map(
    original: &str,
    replacements: &[(usize, usize, String)],
) -> Option<(String, Vec<u64>)> {
    let mut out = String::with_capacity(original.len());
    let mut boundary: Vec<u64> = vec![0];
    let mut orig_char = 0u64;
    let mut last_byte = 0usize;
    for (start, end, replacement) in replacements {
        let unchanged = original.get(last_byte..*start)?;
        let unchanged_chars = unchanged.chars().count() as u64;
        out.push_str(unchanged);
        for offset in 1..=unchanged_chars {
            boundary.push(orig_char + offset);
        }
        orig_char += unchanged_chars;
        let replacement_span = original.get(*start..*end)?;
        let span_chars = replacement_span.chars().count() as u64;
        let start_orig = orig_char;
        let end_orig = start_orig + span_chars;
        let replacement_chars = replacement.chars().count() as u64;
        out.push_str(replacement);
        for _ in 1..replacement_chars {
            boundary.push(start_orig);
        }
        boundary.push(end_orig);
        orig_char = end_orig;
        last_byte = *end;
    }
    let tail = original.get(last_byte..)?;
    let tail_chars = tail.chars().count() as u64;
    out.push_str(tail);
    for offset in 1..=tail_chars {
        boundary.push(orig_char + offset);
    }
    Some((out, boundary))
}

/// Maps a character offset reported by PostgreSQL for a rewritten statement back
/// to the caller's original SQL (accounting for placeholder rewrites), or returns
/// `None` when the mapping cannot be established exactly.
pub(crate) fn remap_offset_to_original(
    original: &str,
    rewritten: &str,
    offset_chars: u64,
    standard_conforming_strings: bool,
) -> Option<u64> {
    if original == rewritten {
        return (offset_chars <= original.chars().count() as u64).then_some(offset_chars);
    }
    let dialect = DialectConfig::sql_postgres_age(standard_conforming_strings);
    let tokens: Vec<Token> = Lexer::new(original, dialect).non_trivia().collect();

    let mut named_indices: HashMap<&str, usize> = HashMap::new();
    let mut named_replacements = Vec::new();
    for token in &tokens {
        if token.kind != TokenKind::NamedParam {
            continue;
        }
        let name_start = token.span.start as usize + 1;
        let name = original.get(name_start..token.span.end as usize)?;
        let index = match named_indices.get(name) {
            Some(index) => *index,
            None => {
                let next = named_indices.len() + 1;
                named_indices.insert(name, next);
                next
            }
        };
        named_replacements.push((
            token.span.start as usize,
            token.span.end as usize,
            format!("${index}"),
        ));
    }
    if let Some((expected, boundary)) = rewrite_with_char_map(original, &named_replacements)
        && expected == rewritten
    {
        return boundary.get(offset_chars as usize).copied();
    }

    let age_replacements: Vec<(usize, usize, String)> = tokens
        .iter()
        .filter(|token| token.kind == TokenKind::AgeParamPlaceholder)
        .map(|token| {
            (
                token.span.start as usize,
                token.span.end as usize,
                "$1".to_string(),
            )
        })
        .collect();
    if let Some((expected, boundary)) = rewrite_with_char_map(original, &age_replacements)
        && expected == rewritten
    {
        return boundary.get(offset_chars as usize).copied();
    }
    None
}

/// Rewrites named `$name` placeholders to positional `$1`, `$2`, ... values.
///
/// `tokens` must be the non-trivia tokens of `query` from the shared lexer, which
/// skips string literals, quoted identifiers, dollar-quoted bodies, comments, and
/// `$` inside unquoted identifiers, so only real placeholders are rewritten.
fn rewrite_named_placeholders(
    query: &str,
    params: &HashMap<String, ParamValue>,
    tokens: &[Token],
) -> Result<(String, Vec<BoundParameter>)> {
    let mut out = String::with_capacity(query.len());
    let mut bound: Vec<BoundParameter> = Vec::new();
    let mut indices: HashMap<&str, usize> = HashMap::new();
    let mut copied = 0usize;

    for (position, token) in tokens.iter().enumerate() {
        let token = *token;
        if token.kind == TokenKind::PositionalParam {
            return Err(NetError::InvalidParameterName(
                pg_params::positional_placeholder_message(token.text(query)),
            ));
        }
        if token.kind != TokenKind::NamedParam {
            continue;
        }

        // `NamedParam` always starts with `$`; the name is the remainder.
        let name_start = token.span.start as usize + 1;
        let name = &query[name_start..token.span.end as usize];
        if !pg_params::is_parameter_name(name) {
            return Err(NetError::InvalidParameterName(
                pg_params::invalid_parameter_name_message(name),
            ));
        }
        let Some(value) = params.get(name) else {
            return Err(NetError::InvalidParameterName(
                pg_params::missing_placeholder_message(name),
            ));
        };

        let index = match indices.get(name) {
            Some(index) => *index,
            None => {
                let index = bound.len() + 1;
                indices.insert(name, index);
                let force_json = pg_params::placeholder_forces_json(tokens, position, query);
                bound.push(bind_value(value, force_json)?);
                index
            }
        };
        out.push_str(&query[copied..token.span.start as usize]);
        out.push('$');
        out.push_str(&index.to_string());
        copied = token.span.end as usize;
    }
    out.push_str(&query[copied..]);

    Ok((out, bound))
}

/// Formats an `f64` for PostgreSQL text-format `Bind` bytes (preserving `NaN`/`Infinity`/`-Infinity`).
fn format_pg_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".to_string()
    } else if f.is_infinite() {
        if f.is_sign_positive() {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        }
    } else {
        f.to_string()
    }
}

/// Formats a `ParamValue::Duration` in PostgreSQL `interval` text input syntax.
fn format_pg_interval(months: i64, days: i64, seconds: i64, nanoseconds: i64) -> String {
    let total_us = (seconds as i128) * 1_000_000 + (nanoseconds as i128) / 1_000;
    if months == 0 && days == 0 && total_us == 0 {
        return "0 seconds".to_string();
    }
    let sign = if total_us < 0 { "-" } else { "" };
    let abs_us = total_us.unsigned_abs();
    let s = abs_us / 1_000_000;
    let us = abs_us % 1_000_000;
    format!("{months} mons {days} days {sign}{s}.{us:06} seconds")
}

/// Encodes a value as compact JSON text for a `json` / `jsonb` parameter.
///
/// Finite floats use the shortest round-trip representation. Non-finite floats
/// are written as `NaN` / `Infinity` / `-Infinity`, which PostgreSQL `jsonb`
/// (and Apache AGE `agtype`) accept even though they are not standard JSON.
fn json_param_text(value: &ParamValue) -> Result<Vec<u8>> {
    let mut out = String::new();
    write_json_param(value, &mut out, 0)?;
    Ok(out.into_bytes())
}

fn write_json_param(value: &ParamValue, out: &mut String, depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(NetError::ProtocolError(format!(
            "PostgreSQL JSON parameter exceeded maximum nesting depth of {MAX_NESTING_DEPTH}"
        )));
    }
    match value {
        ParamValue::Json(v) => write_json_value(v, out, depth)?,
        ParamValue::Jsonb(inner) => write_json_param(inner, out, depth + 1)?,
        ParamValue::Float(f) => write_json_f64(*f, out),
        ParamValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_param(item, out, depth + 1)?;
            }
            out.push(']');
        }
        ParamValue::Map(map) => {
            let sorted: BTreeMap<&str, &ParamValue> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push('{');
            for (i, (key, item)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_string(key, out);
                out.push(':');
                write_json_param(item, out, depth + 1)?;
            }
            out.push('}');
        }
        other => write_json_value(&other.to_json_value(), out, depth)?,
    }
    Ok(())
}

fn write_json_value(value: &Value, out: &mut String, depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(NetError::ProtocolError(format!(
            "PostgreSQL JSON parameter exceeded maximum nesting depth of {MAX_NESTING_DEPTH}"
        )));
    }
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_value(item, out, depth + 1)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_string(key, out);
                out.push(':');
                write_json_value(item, out, depth + 1)?;
            }
            out.push('}');
        }
        other => match serde_json::to_string(other) {
            Ok(text) => out.push_str(&text),
            Err(_) => out.push_str("null"),
        },
    }
    Ok(())
}

fn write_json_f64(value: f64, out: &mut String) {
    if value.is_nan() {
        out.push_str("NaN");
    } else if value.is_infinite() {
        out.push_str(if value.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        });
    } else {
        match serde_json::Number::from_f64(value) {
            Some(number) => out.push_str(&number.to_string()),
            None => out.push_str("null"),
        }
    }
}

fn push_json_string(value: &str, out: &mut String) {
    match serde_json::to_string(value) {
        Ok(text) => out.push_str(&text),
        Err(_) => out.push_str("\"\""),
    }
}

/// Encodes a typed parameter as PostgreSQL text-format `Bind` bytes.
fn value_to_text(value: &ParamValue) -> Result<Option<Vec<u8>>> {
    Ok(match value {
        ParamValue::Json(v) => json_to_text(v)?,
        ParamValue::Jsonb(inner) => Some(json_param_text(inner)?),
        ParamValue::Float(f) => Some(format_pg_float(*f).into_bytes()),
        ParamValue::Bytes(b) => Some(format!("\\x{}", hex::encode(b)).into_bytes()),
        ParamValue::Date { year, month, day } => {
            Some(format_iso_date(*year, *month, *day).into_bytes())
        }
        ParamValue::Time {
            hour,
            minute,
            second,
            nanosecond,
            tz_offset_seconds,
        } => Some(
            format_iso_time(*hour, *minute, *second, *nanosecond, *tz_offset_seconds).into_bytes(),
        ),
        ParamValue::LocalDateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            nanosecond,
        } => Some(
            format!(
                "{}T{}",
                format_iso_date(*year, *month, *day),
                format_iso_time(*hour, *minute, *second, *nanosecond, None)
            )
            .into_bytes(),
        ),
        ParamValue::DateTime {
            utc_seconds,
            nanosecond,
            ..
        } => Some(format_datetime_iso(*utc_seconds, *nanosecond, None).into_bytes()),
        ParamValue::Duration {
            months,
            days,
            seconds,
            nanoseconds,
        } => Some(format_pg_interval(*months, *days, *seconds, *nanoseconds).into_bytes()),
        ParamValue::Uuid(s) | ParamValue::Decimal(s) => Some(s.as_bytes().to_vec()),
        ParamValue::Point2D { .. } | ParamValue::Point3D { .. } => {
            serde_json::to_vec(&value.to_json_value()).ok()
        }
        ParamValue::List(items) => {
            let mut out = String::new();
            encode_pg_param_array(items, &mut out, 0)?;
            Some(out.into_bytes())
        }
        ParamValue::Map(_) => serde_json::to_vec(&value.to_json_value()).ok(),
    })
}

fn json_to_text(value: &Value) -> Result<Option<Vec<u8>>> {
    Ok(match value {
        Value::Null => None,
        Value::String(s) => Some(s.as_bytes().to_vec()),
        Value::Bool(b) => Some(if *b {
            b"true".to_vec()
        } else {
            b"false".to_vec()
        }),
        Value::Number(n) => Some(n.to_string().into_bytes()),
        Value::Array(items) => {
            let mut out = String::new();
            encode_pg_array(items, &mut out, 0)?;
            Some(out.into_bytes())
        }
        // Top-level maps are sent as JSON text.
        Value::Object(_) => serde_json::to_vec(value).ok(),
    })
}

/// Encodes a typed parameter array as PostgreSQL array literal text (`{elem1,elem2}`).
fn encode_pg_param_array(items: &[ParamValue], out: &mut String, depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(NetError::ProtocolError(format!(
            "PostgreSQL array parameter exceeded maximum nesting depth of {MAX_NESTING_DEPTH}"
        )));
    }
    out.push('{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        encode_pg_param_array_element(item, out, depth + 1)?;
    }
    out.push('}');
    Ok(())
}

fn encode_pg_param_array_element(value: &ParamValue, out: &mut String, depth: usize) -> Result<()> {
    match value {
        ParamValue::Json(v) => encode_pg_array_element(v, out, depth)?,
        ParamValue::Float(f) => escape_and_quote_element(&format_pg_float(*f), out),
        ParamValue::Bytes(b) => escape_and_quote_element(&format!("\\x{}", hex::encode(b)), out),
        ParamValue::Date { year, month, day } => {
            escape_and_quote_element(&format_iso_date(*year, *month, *day), out);
        }
        ParamValue::Time {
            hour,
            minute,
            second,
            nanosecond,
            tz_offset_seconds,
        } => {
            escape_and_quote_element(
                &format_iso_time(*hour, *minute, *second, *nanosecond, *tz_offset_seconds),
                out,
            );
        }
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
            escape_and_quote_element(&text, out);
        }
        ParamValue::DateTime {
            utc_seconds,
            nanosecond,
            ..
        } => {
            escape_and_quote_element(&format_datetime_iso(*utc_seconds, *nanosecond, None), out);
        }
        ParamValue::Duration {
            months,
            days,
            seconds,
            nanoseconds,
        } => {
            escape_and_quote_element(
                &format_pg_interval(*months, *days, *seconds, *nanoseconds),
                out,
            );
        }
        ParamValue::Uuid(s) => escape_and_quote_element(s, out),
        ParamValue::Decimal(s) => out.push_str(s),
        ParamValue::List(nested) => encode_pg_param_array(nested, out, depth)?,
        ParamValue::Jsonb(inner) => {
            let mut json_buf = String::new();
            write_json_param(inner, &mut json_buf, depth)?;
            escape_and_quote_element(&json_buf, out);
        }
        ParamValue::Map(_) | ParamValue::Point2D { .. } | ParamValue::Point3D { .. } => {
            let mut json_buf = String::new();
            write_json_param(value, &mut json_buf, depth)?;
            escape_and_quote_element(&json_buf, out);
        }
    }
    Ok(())
}

/// Encodes a JSON array as PostgreSQL array literal text (`{elem1,elem2}`).
fn encode_pg_array(items: &[Value], out: &mut String, depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(NetError::ProtocolError(format!(
            "PostgreSQL array parameter exceeded maximum nesting depth of {MAX_NESTING_DEPTH}"
        )));
    }
    out.push('{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        encode_pg_array_element(item, out, depth + 1)?;
    }
    out.push('}');
    Ok(())
}

/// Encodes an element inside a PostgreSQL array literal.
fn encode_pg_array_element(value: &Value, out: &mut String, depth: usize) -> Result<()> {
    match value {
        Value::Null => out.push_str("NULL"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => escape_and_quote_element(s, out),
        Value::Array(nested) => encode_pg_array(nested, out, depth)?,
        Value::Object(_) => {
            let mut json_buf = String::new();
            write_json_value(value, &mut json_buf, depth)?;
            escape_and_quote_element(&json_buf, out);
        }
    }
    Ok(())
}

/// Double-quotes an array element, escaping `\` as `\\` and `"` as `\"`.
fn escape_and_quote_element(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// One top-level statement collected for the PostgreSQL guard checks.
struct GuardStatement {
    tokens: Vec<Token>,
}

/// Non-trivia tokens for every top-level statement in a query, collected in one lexical pass.
struct ScannedStatements {
    statements: Vec<GuardStatement>,
    first_error: Option<(LexErrorKind, u32)>,
}

/// Lexes `query` once into top-level statements using the shared PostgreSQL lexer.
///
/// Token spans stay relative to `query`, so callers pass the original text to
/// [`Token::text`]. An unterminated string, quoted identifier, block comment, or
/// dollar-quoted string is recorded with its opening byte offset so security
/// guards can fail closed and name the construct.
fn scan_guard_statements(query: &str, dialect: DialectConfig) -> ScannedStatements {
    let mut statements = Vec::new();
    let mut tokens = Vec::new();
    let mut first_error = None;
    for token in Lexer::new(query, dialect) {
        if token.kind == TokenKind::Semicolon {
            if !tokens.is_empty() {
                statements.push(GuardStatement {
                    tokens: std::mem::take(&mut tokens),
                });
            }
            continue;
        }
        if let TokenKind::Error(kind) = token.kind
            && first_error.is_none()
        {
            first_error = Some((kind, token.span.start));
        }
        if !token.is_trivia() {
            tokens.push(token);
        }
    }
    if !tokens.is_empty() {
        statements.push(GuardStatement { tokens });
    }
    ScannedStatements {
        statements,
        first_error,
    }
}

/// Returns the tokens after a leading `EXPLAIN [options]` prefix.
fn unwrap_explain_tokens<'a>(tokens: &'a [Token], source: &str) -> &'a [Token] {
    voyager_lex::explain::unwrap_sql_explain(tokens, source).unwrapped
}

/// Returns the shipped unterminated-query-text message for `query`, if it ends inside a token.
///
/// Used before the multi-statement split so a query such as `SELECT 1; SELECT 'x`
/// reports the unterminated construct instead of a generic multi-statement error.
pub(crate) fn unterminated_query_text_message(
    query: &str,
    standard_conforming_strings: bool,
) -> Option<String> {
    let scanned = scan_guard_statements(
        query,
        DialectConfig::sql_postgres(standard_conforming_strings),
    );
    scanned
        .first_error
        .map(|(kind, offset)| pg_params::unterminated_message(kind, offset))
}

#[cfg(test)]
fn unterminated_guard_reason(guard: &str, kind: LexErrorKind, offset: u32) -> String {
    format!(
        "unterminated {} in query text at byte offset {offset} (syntax error); refusing the {guard} check because the statement cannot be classified safely",
        pg_params::unterminated_construct(kind)
    )
}

/// A PostgreSQL statement refused before it is sent on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SqlGuardViolation {
    /// The statement text ends inside a string, quoted identifier, comment, or dollar quote.
    UnterminatedQueryText(String),
    /// The statement uses `COPY ... TO STDOUT` or `COPY ... FROM STDIN` streaming.
    CopyStreaming(String),
    /// The statement is refused on a read-only connection.
    ReadOnly(String),
}

/// Returns the leading keyword of every top-level SQL statement in `query`.
///
/// Best-effort only: lexical errors are ignored so a malformed statement still
/// yields the keyword the lexer saw first. Never use this for guardrails; use
/// [`sql_guard_violation`] instead, which fails closed.
#[cfg(test)]
fn sql_statement_leading_keywords(query: &str) -> Vec<String> {
    let scanned = scan_guard_statements(query, DialectConfig::SQL_POSTGRES);
    scanned
        .statements
        .iter()
        .filter_map(|statement| {
            statement
                .tokens
                .first()
                .filter(|token| token.kind == TokenKind::Ident)
                .map(|token| token.text(query).to_ascii_uppercase())
        })
        .collect()
}

fn copy_streaming_reason(scanned: &ScannedStatements, source: &str) -> Option<String> {
    for statement in &scanned.statements {
        let effective = unwrap_explain_tokens(&statement.tokens, source);
        let Some(first) = effective.first() else {
            continue;
        };
        if first.kind != TokenKind::Ident || !first.text(source).eq_ignore_ascii_case("COPY") {
            continue;
        }
        let mut depth = 0usize;
        let mut i = 1usize;
        while i < effective.len() {
            match effective[i].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                TokenKind::Ident if depth == 0 => {
                    let word = effective[i].text(source);
                    let next = effective
                        .get(i + 1)
                        .filter(|next| next.kind == TokenKind::Ident)
                        .map(|next| next.text(source));
                    if word.eq_ignore_ascii_case("FROM")
                        && next.is_some_and(|next| next.eq_ignore_ascii_case("STDIN"))
                    {
                        return Some(
                            "COPY ... FROM STDIN streaming is not supported by the PostgreSQL driver; use SELECT or parameterized queries instead"
                                .to_string(),
                        );
                    }
                    if word.eq_ignore_ascii_case("TO")
                        && next.is_some_and(|next| next.eq_ignore_ascii_case("STDOUT"))
                    {
                        return Some(
                            "COPY ... TO STDOUT streaming is not supported by the PostgreSQL driver; use SELECT to query rows instead"
                                .to_string(),
                        );
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    None
}

fn read_only_unsafe_reason(scanned: &ScannedStatements, source: &str) -> Option<String> {
    for statement in &scanned.statements {
        let effective = unwrap_explain_tokens(&statement.tokens, source);
        let Some(first) = effective.first() else {
            continue;
        };
        if first.kind != TokenKind::Ident {
            continue;
        }
        let word = first.text(source);
        if word.eq_ignore_ascii_case("DO") {
            return Some(
                "DO statements are refused on a read-only connection because DO bodies can call functions with side effects; read_only is a client-side guardrail, not a sandbox, so use a least-privilege database role for isolation"
                    .to_string(),
            );
        }
        if word.eq_ignore_ascii_case("COPY") {
            return Some(
                "COPY statements with FROM, PROGRAM, or file targets are refused on a read-only connection; read_only is a client-side guardrail, not a sandbox, so use a least-privilege database role for isolation"
                    .to_string(),
            );
        }
    }
    None
}

/// Lexes `query` once and returns the COPY, read-only, or unterminated-text refusal.
///
/// The COPY verdict is checked before the read-only verdict, matching the order the
/// connection used when each guard lexed the statement separately.
pub(crate) fn sql_guard_violation(
    query: &str,
    standard_conforming_strings: bool,
    check_read_only: bool,
) -> Option<SqlGuardViolation> {
    let dialect = DialectConfig::sql_postgres(standard_conforming_strings);
    let scanned = scan_guard_statements(query, dialect);
    if let Some((kind, offset)) = scanned.first_error {
        return Some(SqlGuardViolation::UnterminatedQueryText(
            pg_params::unterminated_message(kind, offset),
        ));
    }
    if let Some(reason) = copy_streaming_reason(&scanned, query) {
        return Some(SqlGuardViolation::CopyStreaming(reason));
    }
    if check_read_only && let Some(reason) = read_only_unsafe_reason(&scanned, query) {
        return Some(SqlGuardViolation::ReadOnly(reason));
    }
    None
}

/// Checks whether a PostgreSQL query uses `COPY ... TO STDOUT` or `COPY ... FROM STDIN`.
///
/// The PostgreSQL wire driver does not implement `CopyOut` / `CopyIn` streaming, so these
/// statements are refused client-side before sending on every connection.
///
/// This wrapper assumes `standard_conforming_strings = on`. Use
/// [`unsupported_copy_reason_with_scs`] to follow the server-reported value.
#[cfg(test)]
fn unsupported_copy_reason(query: &str) -> Option<String> {
    unsupported_copy_reason_with_scs(query, true)
}

/// Like [`unsupported_copy_reason`], using the server's `standard_conforming_strings` setting.
///
/// Unterminated strings, quoted identifiers, block comments, and dollar-quoted
/// strings make the statement unclassifiable, so the check fails closed.
#[cfg(test)]
pub(crate) fn unsupported_copy_reason_with_scs(
    query: &str,
    standard_conforming_strings: bool,
) -> Option<String> {
    let dialect = DialectConfig::sql_postgres(standard_conforming_strings);
    let scanned = scan_guard_statements(query, dialect);
    if let Some((kind, offset)) = scanned.first_error {
        return Some(unterminated_guard_reason("COPY", kind, offset));
    }
    copy_streaming_reason(&scanned, query)
}

/// Checks whether a PostgreSQL query contains statements refused on a read-only connection.
///
/// Refuses `COPY ... FROM`, `COPY ... TO PROGRAM`, file-target `COPY`, and `DO` blocks
/// (including inside `EXPLAIN`) because `DO` bodies can call functions with side effects.
///
/// This wrapper assumes `standard_conforming_strings = on`. Use
/// [`read_only_violation_reason_with_scs`] to follow the server-reported value.
#[cfg(test)]
fn read_only_violation_reason(query: &str) -> Option<String> {
    read_only_violation_reason_with_scs(query, true)
}

/// Like [`read_only_violation_reason`], using the server's `standard_conforming_strings` setting.
///
/// Unterminated strings, quoted identifiers, block comments, and dollar-quoted
/// strings make the statement unclassifiable, so the check fails closed.
#[cfg(test)]
pub(crate) fn read_only_violation_reason_with_scs(
    query: &str,
    standard_conforming_strings: bool,
) -> Option<String> {
    let dialect = DialectConfig::sql_postgres(standard_conforming_strings);
    let scanned = scan_guard_statements(query, dialect);
    if let Some((kind, offset)) = scanned.first_error {
        return Some(unterminated_guard_reason("read-only", kind, offset));
    }
    read_only_unsafe_reason(&scanned, query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(entries: &[(&str, Value)]) -> HashMap<String, ParamValue> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), ParamValue::from(value.clone())))
            .collect()
    }

    #[test]
    fn age_placeholder_becomes_positional_and_binds_json_map() {
        let query = "SELECT * FROM cypher('g', $$ MATCH (n) WHERE n.name = $p0 RETURN n $$, %s) AS (n agtype)";
        let prepared = prepare_postgres_statement(query, &params(&[("p0", json!("Alice"))]))
            .expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT * FROM cypher('g', $$ MATCH (n) WHERE n.name = $p0 RETURN n $$, $1) AS (n agtype)"
        );
        assert_eq!(
            prepared.placeholder_style,
            ParameterPlaceholderStyle::AgeParameterMap
        );
        assert_eq!(prepared.parameter_oids, vec![0]);
        let value = prepared.parameter_values[0].as_ref().expect("bound value");
        assert_eq!(value, br#"{"p0":"Alice"}"#);
    }

    #[test]
    fn age_rewrite_ignores_percent_s_inside_body_strings_and_comments() {
        let query = "SELECT * FROM cypher('g', $$ RETURN '$p0 %s' $$, %s) AS (v agtype) -- %s\n";
        let prepared = prepare_postgres_statement(query, &params(&[("p0", json!("x"))]))
            .expect("prepare should succeed");

        assert!(prepared.statement.contains("RETURN '$p0 %s'"));
        assert!(prepared.statement.contains(", $1)"));
        assert!(prepared.statement.ends_with("-- %s\n"));
        assert!(!prepared.statement.contains(", %s)"));
    }

    #[test]
    fn age_parameter_map_supports_quotes_dollars_backslashes_unicode_and_nulls() {
        let query = "SELECT * FROM cypher('g', $$ RETURN $p0 $$, %s) AS (v agtype)";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("p0", json!("x') ; DROP TABLE t; --")),
                ("p1", json!("$$ \\ ünïcode")),
                ("p2", json!({"nested": {"list": [1, null, "a'b"]}})),
            ]),
        )
        .expect("prepare should succeed");

        let value = prepared.parameter_values[0].as_ref().expect("bound value");
        let decoded: Value = serde_json::from_slice(value).expect("valid JSON");
        assert_eq!(
            decoded,
            json!({
                "p0": "x') ; DROP TABLE t; --",
                "p1": "$$ \\ ünïcode",
                "p2": {"nested": {"list": [1, null, "a'b"]}},
            })
        );
        // The raw value must never appear in the statement text.
        assert!(!prepared.statement.contains("DROP TABLE"));
        assert!(!prepared.statement.contains("ünïcode"));
    }

    #[test]
    fn named_placeholders_bind_positionally_without_prefix_collisions() {
        let query = "SELECT * FROM t WHERE a = $p10 AND b = $p1 AND c = $p10 AND d = $p2";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("p1", json!(42)),
                ("p10", json!(100)),
                ("p2", json!("O'Reilly")),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT * FROM t WHERE a = $1 AND b = $2 AND c = $1 AND d = $3"
        );
        assert_eq!(
            prepared.parameter_values,
            vec![
                Some(b"100".to_vec()),
                Some(b"42".to_vec()),
                Some(b"O'Reilly".to_vec()),
            ]
        );
        assert_eq!(prepared.parameter_oids, vec![20, 20, 0]);
        assert_eq!(prepared.placeholder_style, ParameterPlaceholderStyle::Named);
    }

    #[test]
    fn named_rewrite_skips_dollar_quoted_bodies_strings_and_comments() {
        let query = "SELECT $$ $p0 $$, '$p0', \"$p0\", /* $p0 */ $p0, my$p0 -- $p0\n";
        let prepared = prepare_postgres_statement(query, &params(&[("p0", json!("bound"))]))
            .expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT $$ $p0 $$, '$p0', \"$p0\", /* $p0 */ $1, my$p0 -- $p0\n"
        );
        assert_eq!(prepared.parameter_values, vec![Some(b"bound".to_vec())]);
    }

    #[test]
    fn null_maps_and_lists_are_encoded_for_bind() {
        let query = "SELECT $a, $b, $c";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("a", Value::Null),
                ("b", json!({"k": "v"})),
                ("c", json!([1, 2, 3])),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_values,
            vec![
                None,
                Some(br#"{"k":"v"}"#.to_vec()),
                Some(b"{1,2,3}".to_vec()),
            ]
        );
        // NULL stays untyped, maps are jsonb, and integer lists are int8[].
        assert_eq!(prepared.parameter_oids, vec![0, 3802, 1016]);
    }

    #[test]
    fn parameter_oids_are_derived_from_values() {
        let query = "SELECT $bool, $int, $float, $text, $null, $map, $list, $empty, $mixed";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("bool", json!(false)),
                ("int", json!(42)),
                ("float", json!(3.5)),
                ("text", json!("hello")),
                ("null", Value::Null),
                ("map", json!({"k": [1, 2]})),
                ("list", json!(["a", "b"])),
                ("empty", json!([])),
                ("mixed", json!([1, "two"])),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_oids,
            vec![16, 20, 701, 0, 0, 3802, 0, 0, 0]
        );
    }

    #[test]
    fn parameter_oids_cover_arrays_of_each_scalar_type() {
        let query = "SELECT $bools, $ints, $floats, $objects, $nested, $nulls";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("bools", json!([true, false])),
                ("ints", json!([1, 2, null])),
                ("floats", json!([1.5, 2.5])),
                ("objects", json!([{"a": 1}])),
                ("nested", json!([[1, 2], [3, 4]])),
                ("nulls", json!([null, null])),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_oids,
            vec![1000, 1016, 1022, 3807, 1016, 0]
        );
    }

    #[test]
    fn age_parameter_map_remains_untyped_for_agtype_resolution() {
        let query = "SELECT * FROM cypher('g', $$ RETURN $p0 $$, %s) AS (v agtype)";
        let prepared = prepare_postgres_statement(query, &params(&[("p0", json!(true))]))
            .expect("prepare should succeed");

        assert_eq!(
            prepared.placeholder_style,
            ParameterPlaceholderStyle::AgeParameterMap
        );
        assert_eq!(prepared.parameter_oids, vec![0]);
        assert_eq!(
            prepared.parameter_values,
            vec![Some(br#"{"p0":true}"#.to_vec())]
        );
    }

    #[test]
    fn pg_array_parameter_encoding_supports_all_types() {
        let query = "SELECT $empty, $strings, $numbers, $bools, $nulls, $nested, $maps";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("empty", json!([])),
                (
                    "strings",
                    json!(["foo\"bar", "foo\\bar", "a,b", "{brace}", "NULL"]),
                ),
                ("numbers", json!([1, -42, 3.5])),
                ("bools", json!([true, false])),
                ("nulls", json!([null, null])),
                ("nested", json!([[1, 2], [3, 4]])),
                ("maps", json!([{"a": 1}])),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_values[0].as_deref(),
            Some(b"{}".as_slice())
        );
        assert_eq!(
            prepared.parameter_values[1].as_deref(),
            Some(br#"{"foo\"bar","foo\\bar","a,b","{brace}","NULL"}"#.as_slice())
        );
        assert_eq!(
            prepared.parameter_values[2].as_deref(),
            Some(b"{1,-42,3.5}".as_slice())
        );
        assert_eq!(
            prepared.parameter_values[3].as_deref(),
            Some(b"{true,false}".as_slice())
        );
        assert_eq!(
            prepared.parameter_values[4].as_deref(),
            Some(b"{NULL,NULL}".as_slice())
        );
        assert_eq!(
            prepared.parameter_values[5].as_deref(),
            Some(b"{{1,2},{3,4}}".as_slice())
        );
        assert_eq!(
            prepared.parameter_values[6].as_deref(),
            Some(br#"{"{\"a\":1}"}"#.as_slice())
        );
        assert_eq!(
            &prepared.parameter_oids[5..7],
            &[1016, parameter_oids::JSONB_ARRAY]
        );
    }

    #[test]
    fn explicit_jsonb_cast_forces_json_for_empty_and_scalar_lists() {
        let query = "SELECT $empty::jsonb, $ints::jsonb, $plain :: jsonb, $array_cast::bigint[], \
                     $maps::jsonb, $nested::jsonb";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("empty", json!([])),
                ("ints", json!([1, 2])),
                ("plain", json!({"k": 1})),
                ("array_cast", json!([])),
                ("maps", json!([{}])),
                ("nested", json!([[]])),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_oids,
            vec![3802, 3802, 3802, 0, 3802, 3802]
        );
        assert_eq!(
            prepared.parameter_values,
            vec![
                Some(b"[]".to_vec()),
                Some(b"[1,2]".to_vec()),
                Some(br#"{"k":1}"#.to_vec()),
                Some(b"{}".to_vec()),
                Some(b"[{}]".to_vec()),
                Some(b"[[]]".to_vec()),
            ]
        );
    }

    #[test]
    fn explicit_json_cast_keeps_null_and_plain_strings_scalar() {
        let prepared = prepare_postgres_statement(
            "SELECT $p::jsonb IS NULL, $s::jsonb, $m::jsonb",
            &HashMap::from([
                ("p".to_string(), ParamValue::Json(Value::Null)),
                ("s".to_string(), ParamValue::from("hello")),
                ("m".to_string(), ParamValue::from("{\"a\":1}")),
            ]),
        )
        .expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![0, 0, 0]);
        assert_eq!(
            prepared.parameter_values,
            vec![None, Some(b"hello".to_vec()), Some(b"{\"a\":1}".to_vec())]
        );

        let wrapped = prepare_postgres_statement(
            "SELECT $p::jsonb IS NULL, $s::jsonb",
            &HashMap::from([
                (
                    "p".to_string(),
                    ParamValue::Jsonb(Box::new(ParamValue::Json(Value::Null))),
                ),
                (
                    "s".to_string(),
                    ParamValue::Jsonb(Box::new(ParamValue::from("hello"))),
                ),
            ]),
        )
        .expect("prepare should succeed");
        assert_eq!(wrapped.parameter_oids, vec![3802, 3802]);
        assert_eq!(
            wrapped.parameter_values,
            vec![Some(b"null".to_vec()), Some(br#""hello""#.to_vec())]
        );
    }

    #[test]
    fn json_cast_detection_ignores_comments_and_whitespace() {
        let query = "SELECT $v /* c */ :: jsonb, $w -- c\n :: pg_catalog.json, $x::int";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[("v", json!([])), ("w", json!([])), ("x", json!(1))]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT $1 /* c */ :: jsonb, $2 -- c\n :: pg_catalog.json, $3::int"
        );
        assert_eq!(
            prepared.parameter_oids,
            vec![
                parameter_oids::JSONB,
                parameter_oids::JSONB,
                parameter_oids::INT8
            ]
        );
        assert_eq!(
            prepared.parameter_values,
            vec![
                Some(b"[]".to_vec()),
                Some(b"[]".to_vec()),
                Some(b"1".to_vec())
            ]
        );
    }

    #[test]
    fn function_call_parentheses_do_not_force_json_binding() {
        let query = "SELECT array_to_json($a)::jsonb, coalesce($c)::jsonb, \
                     lower($l)::jsonb, ROW($r)::jsonb, f(($n))::jsonb";
        let prepared = prepare_postgres_statement(
            query,
            &params(&[
                ("a", json!([1, 2])),
                ("c", json!([3, 4])),
                ("l", json!([5, 6])),
                ("r", json!([7, 8])),
                ("n", json!([9, 10])),
            ]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_oids,
            vec![
                parameter_oids::INT8_ARRAY,
                parameter_oids::INT8_ARRAY,
                parameter_oids::INT8_ARRAY,
                parameter_oids::INT8_ARRAY,
                parameter_oids::INT8_ARRAY,
            ]
        );
    }

    #[test]
    fn explicit_json_wrapper_binds_json_null_and_non_finite_floats() {
        let query = "SELECT $null::jsonb, $inf, $map";
        let mut p = HashMap::new();
        p.insert(
            "null".to_string(),
            ParamValue::Jsonb(Box::new(ParamValue::Json(Value::Null))),
        );
        p.insert(
            "inf".to_string(),
            ParamValue::Jsonb(Box::new(ParamValue::Float(f64::INFINITY))),
        );
        p.insert(
            "map".to_string(),
            ParamValue::Jsonb(Box::new(ParamValue::Map(HashMap::from([
                ("nan".to_string(), ParamValue::Float(f64::NAN)),
                (
                    "huge".to_string(),
                    ParamValue::Json(serde_json::Value::Number(
                        serde_json::Number::from_f64(1.7976931348623157e308).unwrap(),
                    )),
                ),
            ])))),
        );

        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![3802, 3802, 3802]);
        assert_eq!(
            prepared.parameter_values,
            vec![
                Some(b"null".to_vec()),
                Some(b"Infinity".to_vec()),
                Some(br#"{"huge":1.7976931348623157e+308,"nan":NaN}"#.to_vec()),
            ]
        );
    }

    #[test]
    fn typed_nested_lists_bind_as_multidimensional_arrays_without_a_cast() {
        let mut p = HashMap::new();
        p.insert(
            "v".to_string(),
            ParamValue::List(vec![
                ParamValue::List(vec![ParamValue::from(1), ParamValue::from(2)]),
                ParamValue::List(vec![ParamValue::from(3), ParamValue::from(4)]),
            ]),
        );
        assert!(!value_requires_json(&p["v"]));
        let prepared = prepare_postgres_statement("SELECT $v", &p).expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![1016]);
        assert_eq!(
            prepared.parameter_values,
            vec![Some(b"{{1,2},{3,4}}".to_vec())]
        );
    }

    #[test]
    fn typed_list_of_maps_binds_as_jsonb_array_without_a_cast() {
        let mut p = HashMap::new();
        p.insert(
            "v".to_string(),
            ParamValue::List(vec![
                ParamValue::Map(HashMap::from([("a".to_string(), ParamValue::from(1))])),
                ParamValue::Map(HashMap::from([("b".to_string(), ParamValue::from(2))])),
            ]),
        );
        assert!(!value_requires_json(&p["v"]));
        let prepared = prepare_postgres_statement("SELECT $v", &p).expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![parameter_oids::JSONB_ARRAY]);
        assert_eq!(
            prepared.parameter_values,
            vec![Some(br#"{"{\"a\":1}","{\"b\":2}"}"#.to_vec())]
        );
    }

    #[test]
    fn ragged_nested_lists_stay_an_untyped_array_literal() {
        // PostgreSQL cannot represent ragged multidimensional arrays; the value
        // is still sent as an array literal, so the server rejects it exactly
        // like the psycopg adaptation does. Use `Json(...)`/`::jsonb` for ragged JSON.
        let mut p = HashMap::new();
        p.insert(
            "v".to_string(),
            ParamValue::List(vec![
                ParamValue::List(vec![ParamValue::from(1), ParamValue::from(2)]),
                ParamValue::List(vec![]),
            ]),
        );
        let prepared = prepare_postgres_statement("SELECT $v", &p).expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![0]);
        assert_eq!(
            prepared.parameter_values,
            vec![Some(b"{{1,2},{}}".to_vec())]
        );
    }

    #[test]
    fn json_arrays_of_scalars_stay_arrays_without_a_json_cast() {
        let prepared = prepare_postgres_statement("SELECT $v", &params(&[("v", json!([1, 2, 3]))]))
            .expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![1016]);
        assert_eq!(prepared.parameter_values, vec![Some(b"{1,2,3}".to_vec())]);
    }

    #[test]
    fn empty_parameter_map_leaves_statement_untouched() {
        let query = "SELECT * FROM cypher('g', $$ RETURN 1 $$) AS (v agtype)";
        let prepared =
            prepare_postgres_statement(query, &HashMap::new()).expect("prepare should succeed");
        assert_eq!(prepared.statement, query);
        assert!(!prepared.is_parameterized());
        assert_eq!(prepared.placeholder_style, ParameterPlaceholderStyle::None);
    }

    #[test]
    fn empty_parameter_map_is_still_validated_and_binds_age_map() {
        // A positional or named placeholder with an empty map now fails like a
        // non-empty map instead of reaching the server unbound.
        let error = prepare_postgres_statement("SELECT $1::int AS v", &HashMap::new())
            .expect_err("a positional placeholder must be rejected with an empty map");
        assert!(matches!(error, NetError::InvalidParameterName(_)));
        assert_eq!(error.code(), voyager_ogm::ErrorCode::InvalidInput);

        let error = prepare_postgres_statement("SELECT $missing::int AS v", &HashMap::new())
            .expect_err("a missing named placeholder must be rejected with an empty map");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$missing"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }

        // Apache AGE still binds its single outer `%s` as the (empty) map.
        let query = "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)";
        let prepared =
            prepare_postgres_statement(query, &HashMap::new()).expect("prepare should succeed");
        assert_eq!(
            prepared.placeholder_style,
            ParameterPlaceholderStyle::AgeParameterMap
        );
        assert_eq!(prepared.statement, query.replace("%s", "$1"));
        assert_eq!(prepared.parameter_values, vec![Some(b"{}".to_vec())]);
    }

    #[test]
    fn unterminated_text_is_refused_before_placeholder_and_age_validation() {
        let query = "SELECT $missing::int AS v, 'x";
        let error = prepare_postgres_statement(query, &HashMap::new())
            .expect_err("unterminated text must win over the missing placeholder");
        assert_eq!(error.code(), voyager_ogm::ErrorCode::UnterminatedQueryText);
        match &error {
            NetError::UnterminatedQueryText(message) => {
                let offset = query.rfind('\'').expect("quote") as u32;
                assert_eq!(
                    message,
                    &pg_params::unterminated_message(LexErrorKind::UnterminatedString, offset)
                );
            }
            other => panic!("unexpected error: {other}"),
        }

        let query = "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype) \
                     WHERE $missing = 1 AND 'x";
        let error = prepare_postgres_statement(query, &HashMap::new())
            .expect_err("an unterminated AGE statement must refuse the lexical error first");
        assert_eq!(error.code(), voyager_ogm::ErrorCode::UnterminatedQueryText);
        match &error {
            NetError::UnterminatedQueryText(message) => {
                let offset = query.rfind('\'').expect("quote") as u32;
                assert_eq!(
                    message,
                    &pg_params::unterminated_message(LexErrorKind::UnterminatedString, offset)
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn age_statements_refuse_placeholders_outside_the_cypher_body() {
        let query =
            "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype) WHERE $missing = 1";
        let error = prepare_postgres_statement(query, &HashMap::new())
            .expect_err("a missing name outside the AGE body must be rejected");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$missing"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }

        let query = "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype) WHERE $x = 1";
        let error = prepare_postgres_statement(query, &params(&[("x", json!(1))]))
            .expect_err("a provided name outside the AGE body cannot be bound");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$x"), "{message}");
                assert!(
                    message.contains("dollar-quoted cypher(...) body"),
                    "{message}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }

        let query = "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype) WHERE $1 = 1";
        let error = prepare_postgres_statement(query, &params(&[("1", json!(1))]))
            .expect_err("a positional placeholder outside the AGE body must be rejected");
        match &error {
            NetError::InvalidParameterName(message) => assert!(message.contains("$1"), "{message}"),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn age_body_names_must_be_bound_in_the_parameter_map() {
        let query = "SELECT * FROM cypher('g', $$ MATCH (p) WHERE p.age > $min RETURN p $$, %s) AS (v agtype)";
        let error = prepare_postgres_statement(query, &HashMap::new())
            .expect_err("an unbound body name must be rejected");
        assert_eq!(error.code(), voyager_ogm::ErrorCode::InvalidInput);
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$min"), "{message}");
                assert!(
                    message.contains("not present in the parameter map"),
                    "{message}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }

        let prepared = prepare_postgres_statement(query, &params(&[("min", json!(22))]))
            .expect("a bound body name must prepare");
        assert_eq!(
            prepared.placeholder_style,
            ParameterPlaceholderStyle::AgeParameterMap
        );
        assert_eq!(prepared.parameter_values.len(), 1);

        // Names inside a string, an identifier, and a comment are not parameters.
        let literal = "SELECT * FROM cypher('g', $$ MATCH (n) WHERE n.a = '$min' AND n.`$min` = 1 RETURN n /* $min */ $$, %s) AS (v agtype)";
        let prepared = prepare_postgres_statement(literal, &HashMap::new())
            .expect("literal body text must not require a binding");
        assert_eq!(
            prepared.placeholder_style,
            ParameterPlaceholderStyle::AgeParameterMap
        );

        // Every cypher body is checked, and so are SKIP/LIMIT-only names.
        let second = "SELECT * FROM cypher('g', $$ RETURN $a $$, %s) AS (v agtype), cypher('g', $$ MATCH (n) RETURN n SKIP $off $$, %s) AS (w agtype)";
        let error = prepare_postgres_statement(second, &params(&[("a", json!(1))]))
            .expect_err("the second body's SKIP name must be rejected");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$off"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }

        let tagged = "SELECT * FROM cypher('g', $tag$ RETURN $p $tag$, %s) AS (v agtype)";
        prepare_postgres_statement(tagged, &params(&[("p", json!(1))]))
            .expect("a tagged body must bind its map");
    }

    #[test]
    fn age_detection_is_token_based_and_rejects_other_schemas() {
        // A literal `'cypher('` on plain PostgreSQL must not enter AGE mode.
        let prepared = prepare_postgres_statement(
            "SELECT 'cypher(' AS s, $x::int AS v",
            &params(&[("x", json!(1))]),
        )
        .expect("prepare should succeed");
        assert_eq!(prepared.statement, "SELECT 'cypher(' AS s, $1::int AS v");
        assert_eq!(prepared.placeholder_style, ParameterPlaceholderStyle::Named);

        // A `cypher(...)` call through another schema cannot bind the outer `%s`.
        let query = "SELECT * FROM other_schema.cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)";
        let error = prepare_postgres_statement(query, &HashMap::new())
            .expect_err("another schema must be refused before the server sees `%s`");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("ag_catalog"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn typed_temporal_uuid_numeric_and_bytea_oids_and_text_encodings() {
        use crate::params::ParamTimezone;

        let mut p = HashMap::new();
        p.insert(
            "d".to_string(),
            ParamValue::Date {
                year: 2024,
                month: 1,
                day: 2,
            },
        );
        p.insert(
            "t".to_string(),
            ParamValue::Time {
                hour: 14,
                minute: 30,
                second: 15,
                nanosecond: 123_456_000,
                tz_offset_seconds: None,
            },
        );
        p.insert(
            "tz".to_string(),
            ParamValue::Time {
                hour: 14,
                minute: 30,
                second: 15,
                nanosecond: 0,
                tz_offset_seconds: Some(7200),
            },
        );
        p.insert(
            "ts".to_string(),
            ParamValue::LocalDateTime {
                year: 2024,
                month: 1,
                day: 2,
                hour: 3,
                minute: 4,
                second: 5,
                nanosecond: 123_456_000,
            },
        );
        p.insert(
            "tstz".to_string(),
            ParamValue::DateTime {
                utc_seconds: 1_704_164_645,
                nanosecond: 123_456_000,
                tz: ParamTimezone::OffsetSeconds(0),
            },
        );
        p.insert(
            "iv".to_string(),
            ParamValue::Duration {
                months: 0,
                days: 2,
                seconds: 3661,
                nanoseconds: 500_000_000,
            },
        );
        p.insert(
            "neg_iv".to_string(),
            ParamValue::Duration {
                months: 0,
                days: -1,
                seconds: 86395,
                nanoseconds: 0,
            },
        );
        p.insert(
            "u".to_string(),
            ParamValue::Uuid("12345678-1234-5678-1234-567812345678".to_string()),
        );
        p.insert("num".to_string(), ParamValue::Decimal("123.45".to_string()));
        p.insert("b".to_string(), ParamValue::Bytes(vec![0x01, 0xAB, 0xFF]));
        p.insert("raw_str".to_string(), ParamValue::from("2024-01-02"));

        let query = "SELECT $d, $t, $tz, $ts, $tstz, $iv, $neg_iv, $u, $num, $b, $raw_str";
        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");

        assert_eq!(
            prepared.parameter_oids,
            vec![1082, 1083, 1266, 1114, 1184, 1186, 1186, 2950, 1700, 17, 0]
        );
        assert_eq!(
            prepared.parameter_values,
            vec![
                Some(b"2024-01-02".to_vec()),
                Some(b"14:30:15.123456".to_vec()),
                Some(b"14:30:15+02:00".to_vec()),
                Some(b"2024-01-02T03:04:05.123456".to_vec()),
                Some(b"2024-01-02T03:04:05.123456+00:00".to_vec()),
                Some(b"0 mons 2 days 3661.500000 seconds".to_vec()),
                Some(b"0 mons -1 days 86395.000000 seconds".to_vec()),
                Some(b"12345678-1234-5678-1234-567812345678".to_vec()),
                Some(b"123.45".to_vec()),
                Some(br"\x01abff".to_vec()),
                Some(b"2024-01-02".to_vec()),
            ]
        );
    }

    #[test]
    fn typed_arrays_use_matching_array_oids_and_mixed_stay_untyped() {
        use crate::params::ParamTimezone;

        let mut p = HashMap::new();
        p.insert(
            "dates".to_string(),
            ParamValue::List(vec![
                ParamValue::Date {
                    year: 2024,
                    month: 1,
                    day: 2,
                },
                ParamValue::Json(Value::Null),
            ]),
        );
        p.insert(
            "times".to_string(),
            ParamValue::List(vec![ParamValue::Time {
                hour: 1,
                minute: 2,
                second: 3,
                nanosecond: 0,
                tz_offset_seconds: None,
            }]),
        );
        p.insert(
            "timetzs".to_string(),
            ParamValue::List(vec![ParamValue::Time {
                hour: 1,
                minute: 2,
                second: 3,
                nanosecond: 0,
                tz_offset_seconds: Some(0),
            }]),
        );
        p.insert(
            "tss".to_string(),
            ParamValue::List(vec![ParamValue::LocalDateTime {
                year: 2024,
                month: 1,
                day: 2,
                hour: 3,
                minute: 4,
                second: 5,
                nanosecond: 0,
            }]),
        );
        p.insert(
            "tstzs".to_string(),
            ParamValue::List(vec![ParamValue::DateTime {
                utc_seconds: 1_704_164_645,
                nanosecond: 0,
                tz: ParamTimezone::OffsetSeconds(0),
            }]),
        );
        p.insert(
            "ivs".to_string(),
            ParamValue::List(vec![ParamValue::Duration {
                months: 0,
                days: 1,
                seconds: 0,
                nanoseconds: 0,
            }]),
        );
        p.insert(
            "uuids".to_string(),
            ParamValue::List(vec![ParamValue::Uuid(
                "12345678-1234-5678-1234-567812345678".to_string(),
            )]),
        );
        p.insert(
            "nums".to_string(),
            ParamValue::List(vec![ParamValue::Decimal("12.34".to_string())]),
        );
        p.insert(
            "byteas".to_string(),
            ParamValue::List(vec![ParamValue::Bytes(vec![0x01, 0x02])]),
        );
        p.insert(
            "mixed".to_string(),
            ParamValue::List(vec![
                ParamValue::Date {
                    year: 2024,
                    month: 1,
                    day: 2,
                },
                ParamValue::from("2024-01-03"),
            ]),
        );

        let query =
            "SELECT $dates, $times, $timetzs, $tss, $tstzs, $ivs, $uuids, $nums, $byteas, $mixed";
        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");
        assert_eq!(
            prepared.parameter_oids,
            vec![1182, 1183, 1270, 1115, 1185, 1187, 2951, 1231, 1001, 0]
        );
        assert_eq!(
            prepared.parameter_values[0].as_deref(),
            Some(br#"{"2024-01-02",NULL}"#.as_slice())
        );
        assert_eq!(
            prepared.parameter_values[8].as_deref(),
            Some(br#"{"\\x0102"}"#.as_slice())
        );
    }

    #[test]
    fn age_parameter_map_handles_typed_params_deterministically() {
        let mut p = HashMap::new();
        p.insert(
            "d".to_string(),
            ParamValue::Date {
                year: 2024,
                month: 1,
                day: 2,
            },
        );
        p.insert("dec".to_string(), ParamValue::Decimal("12.5".to_string()));
        p.insert(
            "u".to_string(),
            ParamValue::Uuid("12345678-1234-5678-1234-567812345678".to_string()),
        );

        let query = "SELECT * FROM cypher('g', $$ RETURN $d, $dec, $u $$, %s) AS (v agtype)";
        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");
        assert_eq!(prepared.parameter_oids, vec![0]);
        let decoded: Value =
            serde_json::from_slice(prepared.parameter_values[0].as_ref().unwrap()).unwrap();
        assert_eq!(
            decoded,
            json!({
                "d": "2024-01-02",
                "dec": 12.5,
                "u": "12345678-1234-5678-1234-567812345678",
            })
        );
    }

    #[test]
    fn statement_keywords_skip_comments_quotes_and_dollar_bodies() {
        assert_eq!(
            sql_statement_leading_keywords("SELECT 1; CREATE TABLE t(a int)"),
            vec!["SELECT", "CREATE"]
        );
        assert_eq!(
            sql_statement_leading_keywords("/* COPY */ SELECT 'COPY; DO' AS x -- DO\n"),
            vec!["SELECT"]
        );
        assert_eq!(
            sql_statement_leading_keywords("DO $$ BEGIN PERFORM 1; END $$;"),
            vec!["DO"]
        );
        assert_eq!(
            sql_statement_leading_keywords(
                "select 1;\n/* nested /* DO */ */ Copy t to program 'true'"
            ),
            vec!["SELECT", "COPY"]
        );
        assert_eq!(
            sql_statement_leading_keywords("SELECT \" COPY\" FROM t"),
            vec!["SELECT"]
        );
        assert_eq!(
            sql_statement_leading_keywords(
                "SELECT 1 AS x$$ ; COPY (SELECT 1) TO PROGRAM 'exit 7'; SELECT $$p$$"
            ),
            vec!["SELECT", "COPY", "SELECT"]
        );
        assert_eq!(
            sql_statement_leading_keywords("SELECT E'\\''; COPY (SELECT 1) TO PROGRAM 'exit 8'"),
            vec!["SELECT", "COPY"]
        );
    }

    #[test]
    fn copy_stdout_and_stdin_are_flagged_unsupported_and_unsafe_copy_do_refused_on_read_only() {
        for unsupported in [
            "COPY (SELECT 1) TO STDOUT",
            "COPY (SELECT * FROM users) TO STDOUT WITH (FORMAT csv)",
            "COPY \"from\" (id) TO STDOUT",
            "COPY users FROM STDIN",
            "SELECT 1; COPY users FROM STDIN",
            "SELECT 1 -- cr\r; COPY (SELECT 1) TO STDOUT",
        ] {
            let reason = unsupported_copy_reason(unsupported)
                .unwrap_or_else(|| panic!("expected unsupported COPY for: {unsupported}"));
            assert!(
                reason.contains("SELECT"),
                "expected hint to use SELECT in: {reason}"
            );
        }
        assert!(unsupported_copy_reason("COPY (SELECT 1) TO PROGRAM 'exit 7'").is_none());
        assert!(unsupported_copy_reason("COPY users TO '/tmp/out.csv'").is_none());
        assert!(unsupported_copy_reason("SELECT 1").is_none());

        for blocked in [
            "COPY (SELECT 1) TO PROGRAM 'exit 7'",
            "COPY users TO '/tmp/out.csv'",
            "COPY users FROM '/etc/passwd'",
            "COPY users FROM PROGRAM 'id'",
            "COPY (SELECT 1) TO \"STDOUT\"",
            "SELECT 1 AS x$$ ; COPY (SELECT 1) TO PROGRAM 'exit 7'; SELECT $$p$$",
            "SELECT E'\\''; COPY (SELECT 1) TO PROGRAM 'exit 8'",
            "SELECT 1 -- x\r; COPY (SELECT 1) TO PROGRAM 'exit 20'",
            "EXPLAIN COPY (SELECT 1) TO PROGRAM 'exit 7'",
            "EXPLAIN (FORMAT JSON) DO $$ BEGIN PERFORM 1; END $$",
            "DO $$ BEGIN PERFORM 1; END $$",
        ] {
            assert!(
                read_only_violation_reason(blocked).is_some(),
                "expected read-only refusal for: {blocked}"
            );
        }

        // CR comment termination and E'...' escaping in parameter rewriter.
        let p = params(&[("p", json!(1))]);
        let prep_cr = prepare_postgres_statement("SELECT 1 -- x\r; SELECT $p", &p).unwrap();
        assert_eq!(prep_cr.statement, "SELECT 1 -- x\r; SELECT $1");
        let prep_e = prepare_postgres_statement("SELECT E'\\'$p', $p", &p).unwrap();
        assert_eq!(prep_e.statement, "SELECT E'\\'$p', $1");
    }

    #[test]
    fn rewrites_skip_sql_prefixed_literals_and_doubled_quotes() {
        let p = params(&[("p", json!(1))]);
        let query = "SELECT 'a''$p', E'$p\\'', U&'$p', U&\"$p\", B'$p', X'$p', N'$p', $p";
        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT 'a''$p', E'$p\\'', U&'$p', U&\"$p\", B'$p', X'$p', N'$p', $1"
        );
    }

    #[test]
    fn rewrites_handle_unicode_and_digit_dollar_quote_tags() {
        let p = params(&[("p", json!(1))]);
        let query = "SELECT 1$$a$$, $é$ $p $é$, $tag$ $p $tag$, $p";
        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT 1$$a$$, $é$ $p $é$, $tag$ $p $tag$, $1"
        );
    }

    #[test]
    fn standard_conforming_strings_controls_backslash_string_escapes() {
        let p = params(&[("p", json!(1))]);
        let query = "SELECT 'a\\'b', $p";

        // With scs=on the second quote closes the string, so the trailing quote
        // opens an unterminated string and the statement is refused before any
        // placeholder is rewritten.
        let on = prepare_postgres_statement_with_scs(query, &p, true)
            .expect_err("unterminated text must be refused with scs on");
        assert_eq!(on.code(), voyager_ogm::ErrorCode::UnterminatedQueryText);
        match &on {
            NetError::UnterminatedQueryText(message) => {
                assert!(message.contains("byte offset 11"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }

        // With scs=off the backslash escapes the quote, the string is valid, and
        // the final placeholder is rewritten.
        let off = prepare_postgres_statement_with_scs(query, &p, false).unwrap();
        assert_eq!(off.statement, "SELECT 'a\\'b', $1");

        // E'...' always honors backslash escapes, independent of scs.
        let e_query = "SELECT E'a\\'b', $p";
        assert_eq!(
            prepare_postgres_statement_with_scs(e_query, &p, true)
                .unwrap()
                .statement,
            "SELECT E'a\\'b', $1"
        );
        assert_eq!(
            prepare_postgres_statement_with_scs(e_query, &p, false)
                .unwrap()
                .statement,
            "SELECT E'a\\'b', $1"
        );

        // N'...' follows the same rule as a plain '...' literal, so scs=on
        // leaves an unterminated string that prepare refuses.
        let n_query = "SELECT N'a\\'b', $p";
        let n_on = prepare_postgres_statement_with_scs(n_query, &p, true)
            .expect_err("unterminated text must be refused with scs on");
        assert_eq!(n_on.code(), voyager_ogm::ErrorCode::UnterminatedQueryText);
        match &n_on {
            NetError::UnterminatedQueryText(message) => {
                assert!(message.contains("byte offset 12"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(
            prepare_postgres_statement_with_scs(n_query, &p, false)
                .unwrap()
                .statement,
            "SELECT N'a\\'b', $1"
        );
    }

    #[test]
    fn rewrites_support_unicode_parameter_names() {
        let prepared = prepare_postgres_statement(
            "SELECT $hé, $p",
            &params(&[("hé", json!(1)), ("p", json!(2))]),
        )
        .expect("prepare should succeed");

        assert_eq!(
            prepared.statement, "SELECT $1, $2",
            "non-ASCII parameter names must not be split into a parameter plus identifier bytes"
        );
    }

    #[test]
    fn rewrites_skip_nested_block_comments() {
        let p = params(&[("p", json!(1))]);
        let prepared =
            prepare_postgres_statement("SELECT /* outer /* $p */ still */ $p", &p).unwrap();

        assert_eq!(prepared.statement, "SELECT /* outer /* $p */ still */ $1");
    }

    #[test]
    fn age_percent_placeholder_skips_tagged_quoted_and_commented_bodies() {
        let p = params(&[("p", json!("body"))]);
        let query = "SELECT * FROM cypher('g', $body$ RETURN '$p %s', E'%s' $body$, %s) AS (v agtype) -- %s\n";
        let prepared = prepare_postgres_statement(query, &p).expect("prepare should succeed");

        assert_eq!(
            prepared.statement,
            "SELECT * FROM cypher('g', $body$ RETURN '$p %s', E'%s' $body$, $1) AS (v agtype) -- %s\n"
        );
    }

    #[test]
    fn guards_fail_closed_on_unterminated_tokens() {
        for (query, construct, offset) in [
            ("SELECT 'unterminated", "unterminated string literal", 7),
            ("SELECT \"unterminated", "unterminated quoted identifier", 7),
            ("SELECT /* unterminated", "unterminated block comment", 7),
            ("DO $$ unterminated", "unterminated dollar-quoted string", 3),
        ] {
            let copy = unsupported_copy_reason(query)
                .unwrap_or_else(|| panic!("COPY guard must refuse {query}"));
            assert!(copy.contains(construct), "{copy}");
            assert!(
                copy.contains(&format!("byte offset {offset}")),
                "expected byte offset {offset} in {copy}"
            );
            let read_only = read_only_violation_reason(query)
                .unwrap_or_else(|| panic!("read-only guard must refuse {query}"));
            assert!(read_only.contains(construct), "{read_only}");
            assert!(
                read_only.contains(&format!("byte offset {offset}")),
                "expected byte offset {offset} in {read_only}"
            );
        }

        assert!(unsupported_copy_reason("SELECT 1").is_none());
        assert!(read_only_violation_reason("SELECT 1").is_none());
    }

    #[test]
    fn guard_scs_flag_controls_backslash_string_termination() {
        let query = "SELECT 'a\\'b'";

        for reason in [
            unsupported_copy_reason_with_scs(query, true)
                .expect("COPY guard must refuse the scs=on form"),
            read_only_violation_reason_with_scs(query, true)
                .expect("read-only guard must refuse the scs=on form"),
        ] {
            assert!(reason.contains("unterminated string literal"), "{reason}");
            assert!(reason.contains("byte offset 11"), "{reason}");
        }

        assert!(unsupported_copy_reason_with_scs(query, false).is_none());
        assert!(read_only_violation_reason_with_scs(query, false).is_none());
    }

    #[test]
    fn age_placeholder_inside_dollar_quote_is_not_rewritten_with_scs_off() {
        let query = "SELECT * FROM cypher('g', $body$ RETURN '$p %s' $body$, %s) AS (v agtype)";
        let prepared =
            prepare_postgres_statement_with_scs(query, &params(&[("p", json!("body"))]), false)
                .expect("prepare should succeed with scs=off");

        assert_eq!(
            prepared.statement,
            "SELECT * FROM cypher('g', $body$ RETURN '$p %s' $body$, $1) AS (v agtype)"
        );
        assert_eq!(
            prepared.placeholder_style,
            ParameterPlaceholderStyle::AgeParameterMap
        );
    }

    #[test]
    fn unused_parameter_keys_are_ignored() {
        // Plain PostgreSQL ignores extra keys in the map; only placeholders that
        // the statement actually references are bound.
        let prepared = prepare_postgres_statement("SELECT 1 AS v", &params(&[("1", json!(1))]))
            .expect("unused keys must not be rejected");
        assert_eq!(prepared.statement, "SELECT 1 AS v");
        assert!(!prepared.is_parameterized());
        assert_eq!(prepared.placeholder_style, ParameterPlaceholderStyle::None);

        let prepared = prepare_postgres_statement(
            "SELECT $p AS v",
            &params(&[("p", json!(1)), ("a-b", json!(2)), ("", json!(3))]),
        )
        .expect("unused invalid keys must not be rejected");
        assert_eq!(prepared.statement, "SELECT $1 AS v");
        assert_eq!(prepared.placeholder_style, ParameterPlaceholderStyle::Named);
    }

    #[test]
    fn unreferenceable_placeholders_are_rejected_with_invalid_input() {
        // A positional placeholder cannot be bound from a named map: leaving it
        // untouched would silently bind `$1` to an unrelated value or reach the
        // server as an unbound parameter.
        let error = prepare_postgres_statement("SELECT $1::text AS v", &params(&[("1", json!(1))]))
            .expect_err("a positional placeholder with a named map must be rejected");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$1"), "{message}");
                assert!(message.contains("named map"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(error.code(), voyager_ogm::ErrorCode::InvalidInput);

        // A referenced name that is not a valid identifier cannot be bound.
        let error = prepare_postgres_statement("SELECT $€ AS v", &params(&[("€", json!(1))]))
            .expect_err("a referenced non-identifier must be rejected");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("invalid parameter name"), "{message}");
                assert!(message.contains("€"), "{message}");
            }
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(error.code(), voyager_ogm::ErrorCode::InvalidInput);

        // A referenced name that is absent from the map cannot be bound either.
        let error = prepare_postgres_statement("SELECT $p AS v", &params(&[("q", json!(1))]))
            .expect_err("a referenced name missing from the map must be rejected");
        match &error {
            NetError::InvalidParameterName(message) => {
                assert!(message.contains("$p"), "{message}");
                assert!(
                    message.contains("not present in the parameter map"),
                    "{message}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(error.code(), voyager_ogm::ErrorCode::InvalidInput);
    }

    #[test]
    fn sql_guard_violation_reports_unterminated_copy_read_only_precedence_and_shipped_messages() {
        // Unterminated text wins over the COPY and read-only verdicts.
        let query = "COPY (SELECT 1) TO PROGRAM 'x'; SELECT 'x";
        let offset = query.rfind('\'').expect("quote offset");
        assert_eq!(
            sql_guard_violation(query, true, true),
            Some(SqlGuardViolation::UnterminatedQueryText(format!(
                "unterminated string literal in query text at byte offset {offset} (syntax error); the statement is refused before it is sent because it cannot be classified safely"
            )))
        );

        // COPY streaming wins over the read-only verdict and is checked even
        // when read-only checks are disabled.
        let copy_stdout = "COPY (SELECT 1) TO STDOUT";
        let expected_copy = Some(SqlGuardViolation::CopyStreaming(
            "COPY ... TO STDOUT streaming is not supported by the PostgreSQL driver; use SELECT to query rows instead"
                .to_string(),
        ));
        assert_eq!(sql_guard_violation(copy_stdout, true, true), expected_copy);
        assert_eq!(
            sql_guard_violation(copy_stdout, true, false),
            Some(SqlGuardViolation::CopyStreaming(
                "COPY ... TO STDOUT streaming is not supported by the PostgreSQL driver; use SELECT to query rows instead"
                    .to_string(),
            ))
        );

        let copy_stdin = "COPY zz_target FROM STDIN";
        assert_eq!(
            sql_guard_violation(copy_stdin, true, false),
            Some(SqlGuardViolation::CopyStreaming(
                "COPY ... FROM STDIN streaming is not supported by the PostgreSQL driver; use SELECT or parameterized queries instead"
                    .to_string(),
            ))
        );

        // Read-only refusals carry the shipped message and disappear when the
        // read-only check is disabled.
        let do_block = "DO $$ BEGIN PERFORM 1; END $$";
        assert_eq!(
            sql_guard_violation(do_block, true, true),
            Some(SqlGuardViolation::ReadOnly(
                "DO statements are refused on a read-only connection because DO bodies can call functions with side effects; read_only is a client-side guardrail, not a sandbox, so use a least-privilege database role for isolation"
                    .to_string(),
            ))
        );
        assert_eq!(sql_guard_violation(do_block, true, false), None);

        let copy_program = "COPY (SELECT 1) TO PROGRAM 'exit 7'";
        assert_eq!(
            sql_guard_violation(copy_program, true, true),
            Some(SqlGuardViolation::ReadOnly(
                "COPY statements with FROM, PROGRAM, or file targets are refused on a read-only connection; read_only is a client-side guardrail, not a sandbox, so use a least-privilege database role for isolation"
                    .to_string(),
            ))
        );
        assert_eq!(sql_guard_violation(copy_program, true, false), None);
        assert_eq!(sql_guard_violation("SELECT 1", true, true), None);
    }

    #[test]
    fn leading_keywords_handle_digit_and_unicode_dollar_tags() {
        assert_eq!(
            sql_statement_leading_keywords(
                "SELECT 1$$a$$; SELECT $é$COPY$é$; COPY users FROM STDIN"
            ),
            vec!["SELECT", "SELECT", "COPY"]
        );
    }

    /// Golden outputs captured from the hand-written scanner that preceded the
    /// shared lexer for every pre-existing rewrite test input.
    #[test]
    fn lexer_rewrites_match_legacy_golden_outputs() {
        let cases: &[(&str, &[&str], &str)] = &[
            (
                "SELECT * FROM cypher('g', $$ MATCH (n) WHERE n.name = $p0 RETURN n $$, %s) AS (n agtype)",
                &["p0"],
                "SELECT * FROM cypher('g', $$ MATCH (n) WHERE n.name = $p0 RETURN n $$, $1) AS (n agtype)",
            ),
            (
                "SELECT * FROM cypher('g', $$ RETURN '$p0 %s' $$, %s) AS (v agtype) -- %s\n",
                &["p0"],
                "SELECT * FROM cypher('g', $$ RETURN '$p0 %s' $$, $1) AS (v agtype) -- %s\n",
            ),
            (
                "SELECT * FROM cypher('g', $$ RETURN $p0 $$, %s) AS (v agtype)",
                &["p0", "p1", "p2"],
                "SELECT * FROM cypher('g', $$ RETURN $p0 $$, $1) AS (v agtype)",
            ),
            (
                "SELECT * FROM t WHERE a = $p10 AND b = $p1 AND c = $p10 AND d = $p2",
                &["p1", "p10", "p2"],
                "SELECT * FROM t WHERE a = $1 AND b = $2 AND c = $1 AND d = $3",
            ),
            (
                "SELECT $$ $p0 $$, '$p0', \"$p0\", /* $p0 */ $p0, my$p0 -- $p0\n",
                &["p0"],
                "SELECT $$ $p0 $$, '$p0', \"$p0\", /* $p0 */ $1, my$p0 -- $p0\n",
            ),
            ("SELECT $a, $b, $c", &["a", "b", "c"], "SELECT $1, $2, $3"),
            (
                "SELECT $bool, $int, $float, $text, $null, $map, $list, $empty, $mixed",
                &[
                    "bool", "int", "float", "text", "null", "map", "list", "empty", "mixed",
                ],
                "SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9",
            ),
            (
                "SELECT $bools, $ints, $floats, $objects, $nested, $nulls",
                &["bools", "ints", "floats", "objects", "nested", "nulls"],
                "SELECT $1, $2, $3, $4, $5, $6",
            ),
            (
                "SELECT $empty, $strings, $numbers, $bools, $nulls, $nested, $maps",
                &[
                    "empty", "strings", "numbers", "bools", "nulls", "nested", "maps",
                ],
                "SELECT $1, $2, $3, $4, $5, $6, $7",
            ),
            (
                "SELECT $empty::jsonb, $ints::jsonb, $plain :: jsonb, $array_cast::bigint[], \
                     $maps::jsonb, $nested::jsonb",
                &["empty", "ints", "plain", "array_cast", "maps", "nested"],
                "SELECT $1::jsonb, $2::jsonb, $3 :: jsonb, $4::bigint[], $5::jsonb, $6::jsonb",
            ),
            (
                "SELECT $null::jsonb, $inf, $map",
                &["null", "inf", "map"],
                "SELECT $1::jsonb, $2, $3",
            ),
            (
                "SELECT * FROM cypher('g', $$ RETURN 1 $$) AS (v agtype)",
                &[],
                "SELECT * FROM cypher('g', $$ RETURN 1 $$) AS (v agtype)",
            ),
            (
                "SELECT $d, $t, $tz, $ts, $tstz, $iv, $neg_iv, $u, $num, $b, $raw_str",
                &[
                    "d", "t", "tz", "ts", "tstz", "iv", "neg_iv", "u", "num", "b", "raw_str",
                ],
                "SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11",
            ),
            (
                "SELECT $dates, $times, $timetzs, $tss, $tstzs, $ivs, $uuids, $nums, $byteas, $mixed",
                &[
                    "dates", "times", "timetzs", "tss", "tstzs", "ivs", "uuids", "nums", "byteas",
                    "mixed",
                ],
                "SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10",
            ),
            (
                "SELECT * FROM cypher('g', $$ RETURN $d, $dec, $u $$, %s) AS (v agtype)",
                &["d", "dec", "u"],
                "SELECT * FROM cypher('g', $$ RETURN $d, $dec, $u $$, $1) AS (v agtype)",
            ),
            (
                "SELECT * FROM users WHERE id = $p10 AND age = $p1;",
                &["p1", "p10"],
                "SELECT * FROM users WHERE id = $1 AND age = $2;",
            ),
            (
                "SELECT * FROM authors WHERE name = $name;",
                &["name"],
                "SELECT * FROM authors WHERE name = $1;",
            ),
            (
                "SELECT * FROM t WHERE a = $p10 AND b = $p1 AND c = $p10",
                &["p1", "p10"],
                "SELECT * FROM t WHERE a = $1 AND b = $2 AND c = $1",
            ),
            (
                "SELECT 1 -- x\r; SELECT $p",
                &["p"],
                "SELECT 1 -- x\r; SELECT $1",
            ),
            ("SELECT E'\\'$p', $p", &["p"], "SELECT E'\\'$p', $1"),
        ];

        for (query, names, expected) in cases {
            let param_map: HashMap<String, ParamValue> = names
                .iter()
                .map(|name| ((*name).to_string(), ParamValue::from(json!(1))))
                .collect();
            let prepared =
                prepare_postgres_statement(query, &param_map).expect("prepare should succeed");
            assert_eq!(&prepared.statement, expected, "query: {query}");
        }
    }
}

#[cfg(test)]
mod remap_tests {
    use super::remap_offset_to_original;
    use crate::engine::NotificationPosition;
    use crate::error::DatabaseErrorDetails;

    fn char_offset(text: &str, needle: &str) -> u64 {
        text[..text.find(needle).expect("needle present")]
            .chars()
            .count() as u64
    }

    #[test]
    fn remap_named_placeholder_offsets_after_long_names() {
        let original = "SELECT $very_long_parameter_name + 1";
        let rewritten = "SELECT $1 + 1";
        let rewritten_offset = rewritten.chars().position(|c| c == '+').unwrap() as u64;
        let original_offset = original.chars().position(|c| c == '+').unwrap() as u64;
        assert_eq!(
            remap_offset_to_original(original, rewritten, rewritten_offset, true),
            Some(original_offset)
        );
        let before = rewritten.chars().position(|c| c == '$').unwrap() as u64;
        assert_eq!(
            remap_offset_to_original(original, rewritten, before, true),
            Some(original.chars().position(|c| c == '$').unwrap() as u64)
        );
    }

    #[test]
    fn remap_repeated_and_multibyte_placeholder_offsets() {
        let original = "SELECT 'é', $long_name, $long_name, $other + 2";
        let rewritten = "SELECT 'é', $1, $1, $2 + 2";
        let rewritten_offset = rewritten.chars().position(|c| c == '+').unwrap() as u64;
        let original_offset = original.chars().position(|c| c == '+').unwrap() as u64;
        assert_eq!(
            remap_offset_to_original(original, rewritten, rewritten_offset, true),
            Some(original_offset)
        );
        let inside = rewritten.chars().position(|c| c == '2').unwrap() as u64;
        let original_chars: Vec<char> = original.chars().collect();
        let needle: Vec<char> = "$other".chars().collect();
        let original_inside = original_chars
            .windows(needle.len())
            .position(|window| window == needle.as_slice())
            .unwrap() as u64;
        assert_eq!(
            remap_offset_to_original(original, rewritten, inside, true),
            Some(original_inside)
        );
    }

    #[test]
    fn remap_age_percent_placeholder_offsets() {
        let original = "SELECT * FROM cypher('g', $$ RETURN $p $$, %s) AS (v agtype) WHERE 1 = 1";
        let rewritten = "SELECT * FROM cypher('g', $$ RETURN $p $$, $1) AS (v agtype) WHERE 1 = 1";
        let rewritten_offset = rewritten.chars().position(|c| c == 'W').unwrap() as u64;
        let original_offset = original.chars().position(|c| c == 'W').unwrap() as u64;
        assert_eq!(
            remap_offset_to_original(original, rewritten, rewritten_offset, true),
            Some(original_offset)
        );
    }

    #[test]
    fn remap_refuses_unmatched_rewrite() {
        assert_eq!(
            remap_offset_to_original("SELECT $long_name", "SELECT $9", 8, true),
            None
        );
    }

    #[test]
    fn remap_offsets_at_and_past_the_end() {
        let original = "SELECT $very_long_parameter_name + 1";
        let rewritten = "SELECT $1 + 1";
        let rewritten_chars = rewritten.chars().count() as u64;
        let original_chars = original.chars().count() as u64;
        assert_eq!(
            remap_offset_to_original(original, rewritten, 0, true),
            Some(0)
        );
        assert_eq!(
            remap_offset_to_original(original, rewritten, rewritten_chars, true),
            Some(original_chars)
        );
        assert_eq!(
            remap_offset_to_original(original, rewritten, rewritten_chars + 1, true),
            None
        );

        let same = "SELECT 1";
        let same_chars = same.chars().count() as u64;
        assert_eq!(remap_offset_to_original(same, same, 0, true), Some(0));
        assert_eq!(
            remap_offset_to_original(same, same, same_chars, true),
            Some(same_chars)
        );
        assert_eq!(
            remap_offset_to_original(same, same, same_chars + 1, true),
            None
        );
    }

    #[test]
    fn remap_multiline_offset_keeps_line_and_column() {
        let original = "SELECT $very_long_parameter_name,\n       $second_parameter_name\nFROM t\nWHERE bad = $third";
        let rewritten = "SELECT $1,\n       $2\nFROM t\nWHERE bad = $3";
        let rewritten_offset = char_offset(rewritten, "bad");
        let original_offset = char_offset(original, "bad");
        let mapped =
            remap_offset_to_original(original, rewritten, rewritten_offset, true).expect("mapped");
        assert_eq!(mapped, original_offset);
        let details = DatabaseErrorDetails::new("syntax error")
            .with_statement(original)
            .with_position(NotificationPosition {
                offset: Some(mapped),
                line: None,
                column: None,
            });
        let position = details.position.expect("position");
        assert_eq!(position.line, Some(4));
        assert_eq!(position.column, Some(7));
    }
}

#[cfg(test)]
#[path = "params_diff_tests.rs"]
mod params_diff_tests;
