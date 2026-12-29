//! Query Spec v1 consumer: JSON document to [`crate::builder::QueryBuilder`] and compiled query.
//!
//! The consumer accepts the same documents the Python bindings have always
//! accepted, including the historical error messages and JSON Pointer paths.
//! Python-specific spellings (tuples, ordered dictionaries and native scalar
//! values) are converted to [`serde_json::Value`] by the bindings before they
//! call this module, so the validation and build logic lives here once.
//!
//! # Example
//!
//! ```
//! use serde_json::json;
//!
//! let spec = json!({
//!     "spec_version": 1,
//!     "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
//!     "projections": [["field", "p", "name", "n"]]
//! });
//!
//! let mut builder = voyager_ogm::spec::build_query(&spec).expect("valid spec");
//! let (arena, root) = builder.try_build().expect("buildable query");
//! assert!(!arena.get(root).is_err());
//!
//! let compiled = voyager_ogm::spec::compile(
//!     &spec,
//!     "cypher",
//!     &voyager_ogm::spec::SpecCompileOptions::default(),
//! )
//! .expect("compilable spec");
//! assert_eq!(compiled.compiled.statement, "MATCH (p:Person) RETURN p.name AS n");
//! ```

use std::collections::HashSet;
use std::fmt;

use serde_json::{Map, Value};

use crate::ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, LabelExpression, LiteralValue,
    MapProjectionElement, NodeHandle, PaginationValue, PathMode, QueryAstArena, UnaryOp,
};
use crate::builder::QueryBuilder;
use crate::cache::global_query_cache;
use crate::compile::{CompileOptions, Dialect, compile_with_warnings};
use crate::error::ErrorCode;
use crate::optimizer::OptimizationLevel;
use crate::schema_diff::EngineTarget;
use crate::scope::projection_column_name;
use crate::spec::{SPEC_REVISION, SPEC_VERSION};
use crate::visitor::CompiledQuery;

/// Maximum expression recursion depth accepted by the consumer.
pub const MAX_AST_DEPTH: usize = 256;

/// Prefix a foreign bridge uses to encode an object key that is not a JSON
/// string.
///
/// JSON object keys are always strings, while the Python bindings must keep the
/// consumer's "object keys must be strings, got number" diagnostics. The bridge
/// therefore encodes such a key with [`encode_non_string_key`]; the consumer
/// recognises it while walking an object and reports the original JSON type.
pub const NON_STRING_KEY_PREFIX: &str = "\u{0}voyager-non-string-key:";

/// Encodes an object key that could not be represented as a JSON string.
///
/// `json_type_name` is the JSON type name of the original key (`number`,
/// `boolean`, `null`, `array`, `object`, or `value`).
pub fn encode_non_string_key(json_type_name: &str) -> String {
    format!("{NON_STRING_KEY_PREFIX}{json_type_name}")
}

fn non_string_key_kind(key: &str) -> Option<&str> {
    key.strip_prefix(NON_STRING_KEY_PREFIX)
}

/// A Query Spec consumer error.
///
/// [`code`](Self::code) is the machine-readable Voyager error code,
/// [`path`](Self::path) is the JSON Pointer to the offending document element
/// (empty for the document root, and `None` when the underlying compiler did
/// not produce a spec path), and [`message`](Self::message) is the exact
/// user-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecError {
    code: ErrorCode,
    path: Option<String>,
    message: String,
    warnings: Vec<String>,
}

impl SpecError {
    /// Creates an error with an explicit code and optional JSON Pointer.
    pub fn new(code: ErrorCode, path: Option<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            path,
            message: message.into(),
            warnings: Vec::new(),
        }
    }

    /// Returns the machine-readable error code.
    pub fn code(&self) -> ErrorCode {
        self.code
    }

    /// Returns the JSON Pointer to the offending element, when one applies.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// Returns the user-facing error message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns warnings produced before the error was raised.
    ///
    /// The Python bindings emit these with the `warnings` module before raising
    /// the error, matching the historical consumer order.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SpecError {}

/// Options for [`compile`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpecCompileOptions {
    /// Graph name used by the SQL/PGQ and Apache AGE emitters.
    pub graph_name: Option<String>,
    /// Whether to run the AST optimiser before emission.
    pub optimize: bool,
    /// Optimiser level name (`minimal`, `standard`, or `aggressive`).
    pub optimization_level: String,
    /// Whether to reuse the global compiled-query cache.
    pub use_cache: bool,
    /// Optional target engine profile for engine-specific compile guards.
    pub engine: Option<EngineTarget>,
    /// Optional server version used by version-gated engine guards.
    pub engine_version: Option<String>,
}

impl Default for SpecCompileOptions {
    fn default() -> Self {
        Self {
            graph_name: None,
            optimize: true,
            optimization_level: "standard".to_string(),
            use_cache: true,
            engine: None,
            engine_version: None,
        }
    }
}

impl SpecCompileOptions {
    /// Creates default compilation options for [`compile`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the target graph name for SQL/PGQ and Apache AGE emitters.
    pub fn with_graph_name(mut self, graph_name: Option<String>) -> Self {
        self.graph_name = graph_name;
        self
    }

    /// Enables or disables AST optimization before emission.
    pub fn with_optimize(mut self, optimize: bool) -> Self {
        self.optimize = optimize;
        self
    }

    /// Sets the optimizer level name (`none`, `minimal`, `standard`, or `aggressive`).
    pub fn with_optimization_level(mut self, level: impl Into<String>) -> Self {
        self.optimization_level = level.into();
        self
    }

    /// Enables or disables reuse of the global compiled-query cache.
    pub fn with_use_cache(mut self, use_cache: bool) -> Self {
        self.use_cache = use_cache;
        self
    }

    /// Sets the target engine profile for engine-specific compile guards.
    pub fn with_engine(mut self, engine: Option<EngineTarget>) -> Self {
        self.engine = engine;
        self
    }

    /// Sets the server version used by version-gated engine guards.
    pub fn with_engine_version(mut self, engine_version: Option<String>) -> Self {
        self.engine_version = engine_version;
        self
    }
}

/// The result of compiling a Query Spec document.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SpecCompileResult {
    /// The emitted statement, parameters, execution mode and columns.
    pub compiled: CompiledQuery,
    /// Non-fatal warnings the caller should surface to the user.
    pub warnings: Vec<String>,
}

/// JSON Pointer to an element of a Query Spec v1 document.
///
/// `/` and `~` are escaped as `~1` and `~0`, as JSON Pointer requires. The
/// document root is the empty string.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SpecPath {
    pointer: String,
}

impl SpecPath {
    fn root() -> Self {
        Self {
            pointer: String::new(),
        }
    }

    fn key(&self, key: &str) -> Self {
        let mut pointer = self.pointer.clone();
        pointer.push('/');
        for ch in key.chars() {
            match ch {
                '~' => pointer.push_str("~0"),
                '/' => pointer.push_str("~1"),
                other => pointer.push(other),
            }
        }
        Self { pointer }
    }

    fn index(&self, index: usize) -> Self {
        let mut pointer = self.pointer.clone();
        pointer.push('/');
        pointer.push_str(&index.to_string());
        Self { pointer }
    }

    fn pointer(&self) -> &str {
        &self.pointer
    }
}

/// JSON type name for a value, used in spec error messages.
fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Renders a scalar value the way JSON spells it, for error messages.
fn render_json_scalar(val: &Value) -> Option<String> {
    match val {
        Value::Null => Some("null".to_string()),
        Value::Bool(boolean) => Some(boolean.to_string()),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(integer.to_string())
            } else if let Some(integer) = number.as_u64() {
                Some(integer.to_string())
            } else {
                number.as_f64().map(|float| float.to_string())
            }
        }
        Value::String(string) => Some(format!(
            "\"{}\"",
            string.replace('\\', "\\\\").replace('"', "\\\"")
        )),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Builds an `INVALID_SPEC` error with the JSON Pointer on the path and in the
/// message.
fn make_spec_err(path: &SpecPath, msg: impl Into<String>) -> SpecError {
    let pointer = path.pointer();
    let msg = msg.into();
    let message = if pointer.is_empty() {
        format!("Invalid query spec at the document root: {msg}")
    } else {
        format!("Invalid query spec at '{pointer}': {msg}")
    };
    SpecError::new(ErrorCode::InvalidSpec, Some(pointer.to_string()), message)
}

fn expected_error(val: &Value, path: &SpecPath, expected: &str) -> SpecError {
    make_spec_err(
        path,
        format!("expected {expected}, got {}", json_type_name(val)),
    )
}

/// Extracts a JSON string for a spec element.
fn extract_string(val: &Value, path: &SpecPath, expected: &str) -> Result<String, SpecError> {
    val.as_str()
        .map(str::to_owned)
        .ok_or_else(|| expected_error(val, path, expected))
}

/// Extracts a JSON boolean for a spec element.
fn extract_bool(val: &Value, path: &SpecPath, expected: &str) -> Result<bool, SpecError> {
    val.as_bool()
        .ok_or_else(|| expected_error(val, path, expected))
}

/// Extracts an unsigned 32-bit integer for a spec element.
fn extract_u32(val: &Value, path: &SpecPath, expected: &str) -> Result<u32, SpecError> {
    match val {
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            if let Some(integer) = number.as_u64()
                && integer <= u64::from(u32::MAX)
            {
                return Ok(integer as u32);
            }
            Err(expected_error(val, path, expected))
        }
        _ => Err(expected_error(val, path, expected)),
    }
}

/// Extracts an unsigned 64-bit integer for a spec element.
fn extract_u64(val: &Value, path: &SpecPath, expected: &str) -> Result<u64, SpecError> {
    match val {
        Value::Number(number) if number.is_i64() || number.is_u64() => number
            .as_u64()
            .ok_or_else(|| expected_error(val, path, expected)),
        _ => Err(expected_error(val, path, expected)),
    }
}

/// Validates an optional `spec_revision` against the supported v1 revision.
///
/// A missing key (or `null`, which means omitted) is revision 1. The revision
/// must be an integer of at least 1; a value above [`SPEC_REVISION`] is
/// rejected because it may use additions this build does not understand.
fn validate_spec_revision(
    revision: Option<&Value>,
    path: &SpecPath,
    what: &str,
) -> Result<(), SpecError> {
    let Some(revision) = revision else {
        return Ok(());
    };
    if revision.is_null() {
        return Ok(());
    }
    let revision_path = path.key("spec_revision");
    let revision = extract_u32(revision, &revision_path, "an integer spec revision")?;
    if revision < 1 {
        return Err(make_spec_err(
            &revision_path,
            format!("Invalid {what} spec_revision: {revision}. The minimum revision is 1."),
        ));
    }
    if revision > SPEC_REVISION {
        return Err(make_spec_err(
            &revision_path,
            format!(
                "{what} requires Query Spec revision {revision}; this Voyager supports up to revision {SPEC_REVISION}."
            ),
        ));
    }
    Ok(())
}

/// Extracts an optional JSON string (a string or `null`).
fn extract_optional_string(
    val: &Value,
    path: &SpecPath,
    expected: &str,
) -> Result<Option<String>, SpecError> {
    match val {
        Value::Null => Ok(None),
        Value::String(string) => Ok(Some(string.clone())),
        _ => Err(expected_error(val, path, expected)),
    }
}

/// Extracts an array of strings.
fn extract_string_array(
    val: &Value,
    path: &SpecPath,
    expected: &str,
) -> Result<Vec<String>, SpecError> {
    let Some(items) = val.as_array() else {
        return Err(expected_error(val, path, expected));
    };
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        let Some(string) = item.as_str() else {
            return Err(expected_error(val, path, expected));
        };
        strings.push(string.to_string());
    }
    Ok(strings)
}

/// The labels or relationship types written on one path step.
///
/// A JSON array keeps the legacy `string[]` meaning (a node-label conjunction
/// or a relationship-type disjunction, parsed with the historical heuristic).
/// A JSON object is the typed `LabelExpr` form.
enum StepLabels {
    Legacy(Vec<String>),
    Expression(LabelExpression),
}

fn parse_step_labels(
    val: &Value,
    path: &SpecPath,
    field: &str,
    kind: &str,
) -> Result<StepLabels, SpecError> {
    if val.is_array() {
        return extract_string_array(val, path, "an array of strings or a LabelExpr object")
            .map(StepLabels::Legacy);
    }
    if val.is_object() {
        return parse_label_expr(val, path, kind, 0, LabelExprMode::Spec)
            .map(StepLabels::Expression);
    }
    Err(make_spec_err(
        path,
        format!(
            "Invalid {field}: expected an array of strings or a LabelExpr object, got {}.",
            json_type_name(val)
        ),
    ))
}

/// Where a typed `LabelExpr` came from, which decides the error code.
#[derive(Clone, Copy)]
enum LabelExprMode {
    /// A Query Spec document: `INVALID_SPEC` with a JSON Pointer.
    Spec,
    /// A fluent builder argument: `INVALID_CLAUSE` with no document pointer.
    Fluent,
}

fn label_expr_error(mode: LabelExprMode, path: &SpecPath, message: impl Into<String>) -> SpecError {
    match mode {
        LabelExprMode::Spec => make_spec_err(path, message),
        LabelExprMode::Fluent => SpecError::new(ErrorCode::InvalidClause, None, message.into()),
    }
}

fn label_expr_expected_error(
    mode: LabelExprMode,
    val: &Value,
    path: &SpecPath,
    expected: &str,
) -> SpecError {
    label_expr_error(
        mode,
        path,
        format!("expected {expected}, got {}", json_type_name(val)),
    )
}

/// Parses a typed `LabelExpr` object.
///
/// The object has exactly one key: `label`, `and`, `or`, `not` or `wildcard`.
/// Each concrete label or relationship type is validated with the same
/// identifier rule every emitter uses, so no part of the expression can carry
/// statement syntax into the compiled text. One core serves the Query Spec
/// consumer and the fluent/PyO3 helpers; only the error code and pointer differ.
fn parse_label_expr(
    val: &Value,
    path: &SpecPath,
    kind: &str,
    depth: usize,
    mode: LabelExprMode,
) -> Result<LabelExpression, SpecError> {
    if depth > MAX_AST_DEPTH {
        return Err(label_expr_error(
            mode,
            path,
            format!("Maximum label expression recursion depth exceeded ({MAX_AST_DEPTH})."),
        ));
    }
    let Some(object) = val.as_object() else {
        return Err(label_expr_error(
            mode,
            path,
            format!(
                "Invalid LabelExpr: expected an object with exactly one of 'label', 'and', 'or', 'not' or 'wildcard', got {}.",
                json_type_name(val)
            ),
        ));
    };
    if object.len() != 1 {
        return Err(label_expr_error(
            mode,
            path,
            "Invalid LabelExpr: expected exactly one key ('label', 'and', 'or', 'not' or 'wildcard').",
        ));
    }
    let Some((key, value)) = object.iter().next() else {
        return Err(label_expr_error(
            mode,
            path,
            "Invalid LabelExpr: expected exactly one key ('label', 'and', 'or', 'not' or 'wildcard').",
        ));
    };
    match key.as_str() {
        "label" => {
            let label_path = path.key("label");
            let Some(name) = value.as_str() else {
                return Err(label_expr_expected_error(
                    mode,
                    value,
                    &label_path,
                    "a string label name",
                ));
            };
            crate::emitters::validate_identifier(kind, name)
                .map_err(|error| label_expr_error(mode, &label_path, error.to_string()))?;
            Ok(LabelExpression::label(name))
        }
        "and" | "or" => {
            let list_path = path.key(key);
            let Some(items) = value.as_array() else {
                return Err(label_expr_expected_error(
                    mode,
                    value,
                    &list_path,
                    "an array of at least two LabelExpr objects",
                ));
            };
            if items.len() < 2 {
                return Err(label_expr_error(
                    mode,
                    &list_path,
                    format!(
                        "Invalid LabelExpr '{key}': expected at least 2 items, got {}.",
                        items.len()
                    ),
                ));
            }
            let mut expressions = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                expressions.push(parse_label_expr(
                    item,
                    &list_path.index(index),
                    kind,
                    depth + 1,
                    mode,
                )?);
            }
            let expression = if key == "and" {
                LabelExpression::and_all(expressions)
            } else {
                LabelExpression::or_all(expressions)
            };
            Ok(expression.expect("a non-empty list always yields an expression"))
        }
        "not" => {
            let inner = parse_label_expr(value, &path.key("not"), kind, depth + 1, mode)?;
            Ok(LabelExpression::not(inner))
        }
        "wildcard" => {
            let wildcard_path = path.key("wildcard");
            match value {
                Value::Bool(true) => Ok(LabelExpression::wildcard()),
                Value::Bool(false) => Err(label_expr_error(
                    mode,
                    &wildcard_path,
                    "Invalid LabelExpr 'wildcard': expected true; omit the key for no wildcard.",
                )),
                _ => Err(label_expr_expected_error(
                    mode,
                    value,
                    &wildcard_path,
                    "the boolean true",
                )),
            }
        }
        other => Err(label_expr_error(
            mode,
            &path.key(other),
            format!(
                "Invalid LabelExpr key {other:?}: expected 'label', 'and', 'or', 'not' or 'wildcard'."
            ),
        )),
    }
}

/// Parses one typed `LabelExpr` JSON object from a Query Spec document.
pub fn parse_label_expression(value: &Value) -> Result<LabelExpression, SpecError> {
    parse_label_expr(value, &SpecPath::root(), "label", 0, LabelExprMode::Spec)
}

/// Parses one typed `LabelExpr` JSON object from a fluent builder argument.
///
/// The fluent and PyO3 paths have no Query Spec document, so an invalid name or
/// shape is `INVALID_CLAUSE` without a JSON Pointer, and the `kind` names the
/// position (`node label` or `relationship type`).
pub fn parse_fluent_label_expression(
    value: &Value,
    kind: &str,
) -> Result<LabelExpression, SpecError> {
    parse_label_expr(value, &SpecPath::root(), kind, 0, LabelExprMode::Fluent)
}

/// Extracts an optional unsigned 32-bit integer (an integer or `null`).
fn extract_optional_u32(
    val: &Value,
    path: &SpecPath,
    expected: &str,
) -> Result<Option<u32>, SpecError> {
    match val {
        Value::Null => Ok(None),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            if let Some(integer) = number.as_u64()
                && integer <= u64::from(u32::MAX)
            {
                return Ok(Some(integer as u32));
            }
            Err(expected_error(val, path, expected))
        }
        _ => Err(expected_error(val, path, expected)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpecMaxHops {
    Null,
    Exact(u32),
    Unbounded,
}

fn extract_max_hops(val: &Value, path: &SpecPath) -> Result<SpecMaxHops, SpecError> {
    match val {
        Value::Null => Ok(SpecMaxHops::Null),
        Value::String(s) if s == "unbounded" => Ok(SpecMaxHops::Unbounded),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            if let Some(integer) = number.as_u64()
                && integer <= u64::from(u32::MAX)
            {
                return Ok(SpecMaxHops::Exact(integer as u32));
            }
            Err(expected_error(
                val,
                path,
                "a non-negative integer, null, or 'unbounded'",
            ))
        }
        _ => Err(expected_error(
            val,
            path,
            "a non-negative integer, null, or 'unbounded'",
        )),
    }
}

/// Recognizes the non-finite float sentinel emitted by the Python binding.
fn json_float_sentinel(value: &Value) -> Option<f64> {
    let Value::Object(members) = value else {
        return None;
    };
    if members.len() != 1 {
        return None;
    }
    let token = members.get("$voyager_float")?.as_str()?;
    match token {
        "NaN" => Some(f64::NAN),
        "Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ => None,
    }
}

/// Converts a JSON literal value into an AST literal.
fn json_to_literal(value: &Value) -> Result<LiteralValue, String> {
    if let Some(float) = json_float_sentinel(value) {
        return Ok(LiteralValue::Float64(float));
    }
    match value {
        Value::Null => Ok(LiteralValue::Null),
        Value::Bool(boolean) => Ok(LiteralValue::Bool(*boolean)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(LiteralValue::Int64(integer))
            } else if let Some(integer) = number.as_u64() {
                i64::try_from(integer)
                    .map(LiteralValue::Int64)
                    .map_err(|_| "Unsupported parameter type: number".to_string())
            } else if let Some(float) = number.as_f64() {
                Ok(LiteralValue::Float64(float))
            } else {
                Err("Unsupported parameter type: number".to_string())
            }
        }
        Value::String(string) => Ok(LiteralValue::String(string.clone())),
        Value::Array(items) => {
            let mut literals = Vec::with_capacity(items.len());
            for item in items {
                literals.push(json_to_literal(item)?);
            }
            Ok(LiteralValue::List(literals))
        }
        Value::Object(members) => {
            let mut entries = Vec::with_capacity(members.len());
            for (key, value) in members {
                if let Some(kind) = non_string_key_kind(key) {
                    return Err(format!("Unsupported parameter type: {kind}"));
                }
                entries.push((key.clone(), json_to_literal(value)?));
            }
            Ok(LiteralValue::Map(entries))
        }
    }
}

fn parse_binary_op(s: &str) -> Result<BinaryOp, String> {
    match s.to_ascii_lowercase().as_str() {
        "=" | "eq" => Ok(BinaryOp::Eq),
        "!=" | "ne" | "neq" | "<>" => Ok(BinaryOp::Neq),
        "<" | "lt" => Ok(BinaryOp::Lt),
        "<=" | "lte" | "le" => Ok(BinaryOp::Lte),
        ">" | "gt" => Ok(BinaryOp::Gt),
        ">=" | "gte" | "ge" => Ok(BinaryOp::Gte),
        "in" => Ok(BinaryOp::In),
        "not_in" | "not in" => Ok(BinaryOp::NotIn),
        "contains" => Ok(BinaryOp::Contains),
        "starts_with" | "startswith" => Ok(BinaryOp::StartsWith),
        "ends_with" | "endswith" => Ok(BinaryOp::EndsWith),
        "=~" | "regex" => Ok(BinaryOp::RegexMatch),
        "and" | "&" => Ok(BinaryOp::And),
        "or" | "|" => Ok(BinaryOp::Or),
        "xor" | "^" => Ok(BinaryOp::Xor),
        "+" | "add" => Ok(BinaryOp::Add),
        "||" | "concat" => Ok(BinaryOp::Concat),
        "-" | "sub" => Ok(BinaryOp::Sub),
        "*" | "mul" => Ok(BinaryOp::Mul),
        "/" | "div" => Ok(BinaryOp::Div),
        "%" | "mod" => Ok(BinaryOp::Mod),
        other => Err(format!("Unknown binary operator: '{other}'")),
    }
}

fn parse_unary_op(s: &str) -> Result<UnaryOp, String> {
    match s.to_ascii_lowercase().as_str() {
        "not" | "~" => Ok(UnaryOp::Not),
        "-" | "neg" => Ok(UnaryOp::Neg),
        "is_null" | "is null" => Ok(UnaryOp::IsNull),
        "is_not_null" | "is not null" => Ok(UnaryOp::IsNotNull),
        other => Err(format!("Unknown unary operator: '{other}'")),
    }
}

/// Parses the direction of an `order_by` entry.
fn parse_order_asc(val: &Value, path: &SpecPath, field: &str) -> Result<bool, SpecError> {
    if let Some(asc) = val.as_bool() {
        return Ok(asc);
    }
    if let Some(s) = val.as_str() {
        match s {
            "ASC" => return Ok(true),
            "DESC" => return Ok(false),
            _ => {}
        }
    }
    Err(make_spec_err(
        path,
        format!(
            "Invalid '{field}': expected a boolean or 'ASC'/'DESC', got {}.",
            json_type_name(val)
        ),
    ))
}

const EXPRESSION_ARRAY_HINT: &str =
    "Use [\"lit\", [...]] for a literal list or [\"list\", [...]] for a list of expressions.";

fn is_known_expr_tag(tag: &str) -> bool {
    matches!(
        tag,
        "prop"
            | "ident"
            | "param"
            | "lit"
            | "lit_date"
            | "lit_datetime"
            | "lit_localdatetime"
            | "lit_time"
            | "lit_localtime"
            | "lit_duration"
            | "lit_point"
            | "bin"
            | "unary"
            | "fn"
            | "case"
            | "list_comp"
            | "pattern_comp"
            | "exists"
            | "count"
            | "collect_subquery"
            | "list"
            | "map"
            | "map_proj"
            | "alias"
            | "label"
    )
}

/// Reads a spec array position, rejecting a non-array with `INVALID_SPEC`.
fn expect_spec_array<'a>(
    val: &'a Value,
    path: &SpecPath,
    field: &str,
) -> Result<&'a Vec<Value>, SpecError> {
    val.as_array().ok_or_else(|| {
        make_spec_err(
            path,
            format!(
                "Invalid '{field}': expected a JSON array (list or tuple), got {}.",
                json_type_name(val)
            ),
        )
    })
}

/// Validates the item count of a fixed-arity spec array.
fn check_spec_arity(
    array: &[Value],
    path: &SpecPath,
    field: &str,
    min_items: usize,
    shape: &str,
) -> Result<(), SpecError> {
    let len = array.len();
    if len < min_items {
        return Err(make_spec_err(
            path,
            format!("Invalid '{field}': expected at least {min_items} item(s) {shape}, got {len}."),
        ));
    }
    Ok(())
}

/// Validates the item count of a fixed-arity spec array against both bounds.
fn check_spec_arity_bounded(
    array: &[Value],
    path: &SpecPath,
    field: &str,
    min_items: usize,
    max_items: usize,
    shape: &str,
) -> Result<(), SpecError> {
    check_spec_arity(array, path, field, min_items, shape)?;
    if array.len() > max_items {
        let extra = &array[max_items];
        return Err(make_spec_err(
            &path.index(max_items),
            format!(
                "Invalid '{field}': unexpected {} after the documented shape {shape}. This position accepts at most {max_items} item(s).",
                json_type_name(extra)
            ),
        ));
    }
    Ok(())
}

/// Converts a compiler validation error into an `INVALID_SPEC` error at `path`.
fn clause_error_at(path: &SpecPath, err: crate::error::Error) -> SpecError {
    match err {
        crate::error::Error::InvalidClause(message) => make_spec_err(path, message),
        other => make_spec_err(path, other.to_string()),
    }
}

/// Rejects a parameter name that is not a portable ASCII identifier or that uses
/// the reserved compiler-generated prefix, reporting the exact JSON Pointer.
fn check_spec_param_name(name: &str, path: &SpecPath) -> Result<(), SpecError> {
    crate::emitters::validate_parameter_name(name).map_err(|err| clause_error_at(path, err))
}

/// Strips one leading `$` from a parameter name.
fn strip_leading_dollar(name: String) -> String {
    match name.strip_prefix('$') {
        Some(stripped) => stripped.to_string(),
        None => name,
    }
}

/// Rejects items past a path step's documented shape unless they are `null`.
fn reject_extra_step_items(
    array: &[Value],
    path: &SpecPath,
    field: &str,
    documented_items: usize,
    shape: &str,
) -> Result<(), SpecError> {
    for (idx, item) in array.iter().enumerate().skip(documented_items) {
        if !item.is_null() {
            return Err(make_spec_err(
                &path.index(idx),
                format!(
                    "Invalid {field}: unexpected {} after the documented shape {shape}. This path step accepts no further items.",
                    json_type_name(item)
                ),
            ));
        }
    }
    Ok(())
}

/// Parses a path step's optional properties item into `property -> expression`
/// pairs.
fn parse_step_properties(
    builder: &mut QueryBuilder,
    array: &[Value],
    idx: usize,
    depth: usize,
    step_path: &SpecPath,
    field: &str,
) -> Result<Vec<(String, NodeHandle)>, SpecError> {
    let Some(item) = array.get(idx) else {
        return Ok(Vec::new());
    };
    if item.is_null() {
        return Ok(Vec::new());
    }
    let properties_path = step_path.index(idx);
    let Some(dict) = item.as_object() else {
        return Err(make_spec_err(
            &properties_path,
            format!(
                "Invalid {field} properties: expected a JSON object mapping property names to expressions, or null, got {}.",
                json_type_name(item)
            ),
        ));
    };
    let mut properties = Vec::with_capacity(dict.len());
    for (key, value) in dict {
        if let Some(kind) = non_string_key_kind(key) {
            return Err(make_spec_err(
                &properties_path,
                format!("Invalid {field} properties: property names must be strings, got {kind}."),
            ));
        }
        let value_path = properties_path.key(key);
        let value_handle = value_to_node_handle(builder, value, depth, &value_path)?;
        properties.push((key.clone(), value_handle));
    }
    Ok(properties)
}

/// Recovers the alias of an `['alias', inner_expression, name]` expression spec.
fn extract_alias_from_expr_spec(
    expr_spec: &Value,
    path: &SpecPath,
) -> Result<Option<String>, SpecError> {
    if let Some(array) = expr_spec.as_array()
        && !array.is_empty()
        && array.first().and_then(Value::as_str) == Some("alias")
    {
        check_spec_arity_bounded(
            array,
            path,
            "expression 'alias'",
            3,
            3,
            "[alias, expression, name]",
        )?;
        let name = extract_string(&array[2], &path.index(2), "a string alias name")?;
        return Ok(Some(name));
    }
    Ok(None)
}

#[inline(never)]
fn handle_prop_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'prop'",
        3,
        3,
        "[prop, variable, property]",
    )?;
    let var = extract_string(&array[1], &path.index(1), "a string variable")?;
    if var.is_empty() {
        return Err(make_spec_err(
            &path.index(1),
            "Invalid 'prop': the variable must be a non-empty string.",
        ));
    }
    let prop = extract_string(&array[2], &path.index(2), "a string property")?;
    Ok(builder.prop(var, prop))
}

#[inline(never)]
fn handle_label_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'label'",
        3,
        3,
        "[label, variable, labels]",
    )?;
    let variable = extract_string(&array[1], &path.index(1), "a string variable")?;
    if variable.is_empty() {
        return Err(make_spec_err(
            &path.index(1),
            "Invalid 'label': the variable must be a non-empty string.",
        ));
    }
    let labels_path = path.index(2);
    let labels = expect_spec_array(&array[2], &labels_path, "label names")?;
    if labels.is_empty() {
        return Err(make_spec_err(
            &labels_path,
            "Invalid 'label': the labels list must contain at least one label name.",
        ));
    }
    let mut names = Vec::with_capacity(labels.len());
    for (index, label) in labels.iter().enumerate() {
        let label_path = labels_path.index(index);
        let name = extract_string(label, &label_path, "a string label name")?;
        if name.is_empty() {
            return Err(make_spec_err(
                &label_path,
                "Invalid 'label': label names must be non-empty strings.",
            ));
        }
        names.push(name);
    }
    Ok(builder.label_predicate(variable, names))
}

#[inline(never)]
fn handle_ident_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(array, path, "expression 'ident'", 2, 2, "[ident, name]")?;
    let name = extract_string(&array[1], &path.index(1), "a string name")?;
    if name.is_empty() {
        return Err(make_spec_err(
            &path.index(1),
            "Invalid 'ident': the identifier must be a non-empty string.",
        ));
    }
    Ok(builder.ident(name))
}

#[inline(never)]
fn handle_param_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(array, path, "expression 'param'", 2, 2, "[param, name]")?;
    let name = extract_string(&array[1], &path.index(1), "a string name")?;
    let name = strip_leading_dollar(name);
    if name.is_empty() {
        return Err(make_spec_err(
            &path.index(1),
            "Invalid 'param': the parameter name must be a non-empty string.",
        ));
    }
    check_spec_param_name(&name, &path.index(1))?;
    Ok(builder.param(name))
}

#[inline(never)]
fn handle_lit_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(array, path, "expression 'lit'", 2, 2, "[lit, value]")?;
    let value_path = path.index(1);
    let lit = json_to_literal(&array[1]).map_err(|message| make_spec_err(&value_path, message))?;
    Ok(builder.literal(lit))
}

fn literal_error(message: crate::Error) -> String {
    match message {
        crate::Error::InvalidClause(message) | crate::Error::InvalidSpec(message) => message,
        other => other.to_string(),
    }
}

#[inline(never)]
fn handle_lit_temporal_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
    kind: &str,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        &format!("expression '{kind}'"),
        2,
        2,
        &format!("[{kind}, iso8601]"),
    )?;
    let value_path = path.index(1);
    let value = extract_string(&array[1], &value_path, "an ISO-8601 string")?.to_string();
    let result = match kind {
        "lit_date" => builder.lit_date(value),
        "lit_datetime" => builder.lit_datetime(value),
        "lit_localdatetime" => builder.lit_localdatetime(value),
        "lit_time" => builder.lit_time(value),
        "lit_localtime" => builder.lit_localtime(value),
        "lit_duration" => builder.lit_duration(value),
        _ => {
            return Err(make_spec_err(
                path,
                format!("Unknown typed literal tag '{kind}'."),
            ));
        }
    };
    result.map_err(|error| make_spec_err(&value_path, literal_error(error)))
}

#[inline(never)]
fn handle_lit_point_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'lit_point'",
        2,
        2,
        "[lit_point, [srid, x, y(, z)]]",
    )?;
    let coords_path = path.index(1);
    let coords = expect_spec_array(&array[1], &coords_path, "lit_point coordinates")?;
    if coords.len() != 3 && coords.len() != 4 {
        return Err(make_spec_err(
            &coords_path,
            format!(
                "Invalid 'lit_point': expected [srid, x, y] or [srid, x, y, z], got {} items.",
                coords.len()
            ),
        ));
    }
    let srid_path = coords_path.index(0);
    let srid = match &coords[0] {
        Value::Number(number) => number.as_u64().and_then(|value| u32::try_from(value).ok()),
        _ => None,
    }
    .ok_or_else(|| {
        make_spec_err(
            &srid_path,
            "Invalid 'lit_point' SRID: expected a non-negative integer.",
        )
    })?;
    let mut values = [0.0f64; 3];
    for (index, value) in coords.iter().enumerate().skip(1) {
        let coord_path = coords_path.index(index);
        let parsed = match value {
            Value::Number(number) => number.as_f64(),
            _ => json_float_sentinel(value),
        }
        .filter(|value| value.is_finite())
        .ok_or_else(|| {
            make_spec_err(
                &coord_path,
                "Invalid 'lit_point' coordinate: expected a finite number.",
            )
        })?;
        values[index - 1] = parsed;
    }
    let literal = if coords.len() == 3 {
        LiteralValue::Point2D {
            srid,
            x: values[0],
            y: values[1],
        }
    } else {
        LiteralValue::Point3D {
            srid,
            x: values[0],
            y: values[1],
            z: values[2],
        }
    };
    literal.validate().map_err(|message| {
        let index = if message.contains("SRID") {
            0
        } else if message.contains("latitude") {
            2
        } else {
            1
        };
        make_spec_err(&coords_path.index(index), message)
    })?;
    let result = if coords.len() == 3 {
        builder.lit_point_2d(srid, values[0], values[1])
    } else {
        builder.lit_point_3d(srid, values[0], values[1], values[2])
    };
    result.map_err(|error| make_spec_err(&coords_path, literal_error(error)))
}

#[inline(never)]
fn handle_fn_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(array, path, "expression 'fn'", 3, 3, "[fn, name, args]")?;
    let name = extract_string(&array[1], &path.index(1), "a string name")?;
    let args_path = path.index(2);
    let args = expect_spec_array(&array[2], &args_path, "fn args")?;
    let mut arg_handles = Vec::with_capacity(args.len());
    for (idx, arg) in args.iter().enumerate() {
        arg_handles.push(value_to_node_handle_with_alias(
            builder,
            arg,
            depth + 1,
            &args_path.index(idx),
            allow_alias,
        )?);
    }
    Ok(builder.function(name, arg_handles))
}

#[inline(never)]
fn handle_case_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'case'",
        4,
        4,
        "[case, operand, branches, else_branch]",
    )?;
    let operand = if array[1].is_null() {
        None
    } else {
        Some(value_to_node_handle_with_alias(
            builder,
            &array[1],
            depth + 1,
            &path.index(1),
            allow_alias,
        )?)
    };
    let branches_path = path.index(2);
    let branches = expect_spec_array(&array[2], &branches_path, "case branches")?;
    let mut parsed_branches = Vec::with_capacity(branches.len());
    for (idx, item) in branches.iter().enumerate() {
        let branch_path = branches_path.index(idx);
        let branch = expect_spec_array(item, &branch_path, "case branch")?;
        check_spec_arity_bounded(branch, &branch_path, "case branch", 2, 2, "[when, then]")?;
        let when = value_to_node_handle_with_alias(
            builder,
            &branch[0],
            depth + 1,
            &branch_path.index(0),
            allow_alias,
        )?;
        let then = value_to_node_handle_with_alias(
            builder,
            &branch[1],
            depth + 1,
            &branch_path.index(1),
            allow_alias,
        )?;
        parsed_branches.push((when, then));
    }
    let else_branch = if array[3].is_null() {
        None
    } else {
        Some(value_to_node_handle_with_alias(
            builder,
            &array[3],
            depth + 1,
            &path.index(3),
            allow_alias,
        )?)
    };
    Ok(builder.case_when(operand, parsed_branches, else_branch))
}

#[inline(never)]
fn handle_list_comp_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'list_comp'",
        5,
        5,
        "[list_comp, variable, list_expr, where_filter, map_expr]",
    )?;
    let var = extract_string(&array[1], &path.index(1), "a string variable")?;
    let list = value_to_node_handle_with_alias(
        builder,
        &array[2],
        depth + 1,
        &path.index(2),
        allow_alias,
    )?;
    let where_filter = if array[3].is_null() {
        None
    } else {
        Some(value_to_node_handle_with_alias(
            builder,
            &array[3],
            depth + 1,
            &path.index(3),
            allow_alias,
        )?)
    };
    let map_expr = if array[4].is_null() {
        None
    } else {
        Some(value_to_node_handle_with_alias(
            builder,
            &array[4],
            depth + 1,
            &path.index(4),
            allow_alias,
        )?)
    };
    Ok(builder.list_comprehension(var, list, where_filter, map_expr))
}

#[inline(never)]
fn handle_pattern_comp_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'pattern_comp'",
        4,
        4,
        "[pattern_comp, path_spec, where_filter, proj_expr]",
    )?;
    let path_handle = build_path(builder, &array[1], depth + 1, &path.index(1))?;
    crate::emitters::validate_pattern_comprehension_path(builder.arena(), path_handle)
        .map_err(|err| clause_error_at(&path.index(1), err))?;
    let where_filter = if array[2].is_null() {
        None
    } else {
        Some(value_to_node_handle_with_alias(
            builder,
            &array[2],
            depth + 1,
            &path.index(2),
            allow_alias,
        )?)
    };
    let projection = value_to_node_handle_with_alias(
        builder,
        &array[3],
        depth + 1,
        &path.index(3),
        allow_alias,
    )?;
    Ok(builder.pattern_comprehension(path_handle, where_filter, projection))
}

#[inline(never)]
fn handle_exists_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'exists'",
        2,
        2,
        "[exists, subquery_spec]",
    )?;
    let sub = build_subquery(builder, &array[1], depth + 1, &path.index(1))?;
    Ok(builder.exists_subquery(sub))
}

#[inline(never)]
fn handle_count_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'count'",
        2,
        2,
        "[count, subquery_spec]",
    )?;
    let sub = build_subquery(builder, &array[1], depth + 1, &path.index(1))?;
    Ok(builder.count_subquery(sub))
}

#[inline(never)]
fn handle_collect_subquery_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'collect_subquery'",
        2,
        2,
        "[collect_subquery, query_spec]",
    )?;
    if !array[1].is_object() {
        return Err(make_spec_err(
            &path.index(1),
            "Invalid 'collect_subquery' payload: a COLLECT subquery must be a complete query spec object, not a path list or expression.",
        ));
    }
    let payload_path = path.index(1);
    if spec_query_has_mutation(&array[1]) {
        return Err(make_spec_err(
            &payload_path,
            "COLLECT subqueries cannot contain mutations: a COLLECT subquery is a read-only expression, so move the write out of it or use a CALL subquery instead",
        ));
    }
    if let Some(projections) = pipeline_helpers::spec_query_return_projections(&array[1])
        && projections.len() != 1
    {
        return Err(make_spec_err(
            &payload_path,
            format!(
                "COLLECT subquery must return exactly 1 column, got {}; end the subquery with a single RETURN projection",
                projections.len()
            ),
        ));
    }
    let sub = build_subquery(builder, &array[1], depth + 1, &payload_path)?;
    Ok(builder.collect_subquery_handle(sub))
}

/// True when a nested query spec contains a write clause at any depth.
fn spec_query_has_mutation(spec: &Value) -> bool {
    let Some(dict) = spec.as_object() else {
        return false;
    };
    if dict
        .get("mutations")
        .and_then(Value::as_array)
        .is_some_and(|mutations| !mutations.is_empty())
    {
        return true;
    }
    for key in ["union", "union_all"] {
        if dict
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|branches| branches.iter().any(spec_query_has_mutation))
        {
            return true;
        }
    }
    let Some(pipeline) = dict.get("pipeline").and_then(Value::as_array) else {
        return false;
    };
    pipeline.iter().any(|item| {
        let Some(item) = item.as_object() else {
            return false;
        };
        if item.contains_key("mutation") {
            return true;
        }
        item.get("call_subquery")
            .and_then(|call| call.as_object())
            .and_then(|call| call.get("query"))
            .is_some_and(spec_query_has_mutation)
    })
}

#[inline(never)]
fn handle_list_literal_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(array, path, "expression 'list'", 2, 2, "[list, items]")?;
    let items_path = path.index(1);
    let items = expect_spec_array(&array[1], &items_path, "list items")?;
    let mut item_handles = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        item_handles.push(value_to_node_handle_with_alias(
            builder,
            item,
            depth + 1,
            &items_path.index(idx),
            allow_alias,
        )?);
    }
    Ok(builder.list_literal(item_handles))
}

/// Parses `["map", [[key, expression], ...]]` into a map-literal AST node.
#[inline(never)]
fn handle_map_literal_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(array, path, "expression 'map'", 2, 2, "[map, entries]")?;
    let entries_path = path.index(1);
    let entries = expect_spec_array(&array[1], &entries_path, "map entries")?;
    let mut seen = HashSet::with_capacity(entries.len());
    let mut parsed = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = entries_path.index(index);
        let pair = expect_spec_array(entry, &entry_path, "map entry")?;
        check_spec_arity_bounded(pair, &entry_path, "map entry", 2, 2, "[key, expression]")?;
        let key_path = entry_path.index(0);
        let key = extract_string(&pair[0], &key_path, "a string map key")?;
        crate::emitters::validate_map_key("map key", &key)
            .map_err(|error| clause_error_at(&key_path, error))?;
        if !seen.insert(key.clone()) {
            return Err(make_spec_err(
                &key_path,
                format!(
                    "Invalid map literal: duplicate key {key:?}; every key in a map literal must be unique"
                ),
            ));
        }
        let value = value_to_node_handle_with_alias(
            builder,
            &pair[1],
            depth + 1,
            &entry_path.index(1),
            allow_alias,
        )?;
        parsed.push((key, value));
    }
    Ok(builder.map_literal(parsed))
}

/// Parses `["map_proj", target, [["prop"|"entry"|"all", ...], ...]]`.
#[inline(never)]
fn handle_map_projection_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'map_proj'",
        3,
        3,
        "[map_proj, target, elements]",
    )?;
    let target = value_to_node_handle_with_alias(
        builder,
        &array[1],
        depth + 1,
        &path.index(1),
        allow_alias,
    )?;
    if !matches!(builder.arena().get(target), Ok(AstNode::Identifier(_))) {
        return Err(make_spec_err(
            &path.index(1),
            "Invalid map projection target: a map projection must target a bound variable (a node, a relationship, or a WITH/UNWIND-bound value); use [\"ident\", name] instead of a property, literal or other expression",
        ));
    }
    let elements_path = path.index(2);
    let elements = expect_spec_array(&array[2], &elements_path, "map projection elements")?;
    if elements.is_empty() {
        return Err(make_spec_err(
            &elements_path,
            "Invalid map projection: at least one selector or entry is required",
        ));
    }
    let mut seen = HashSet::with_capacity(elements.len());
    let mut all_properties = 0usize;
    let mut parsed = Vec::with_capacity(elements.len());
    for (index, element) in elements.iter().enumerate() {
        let element_path = elements_path.index(index);
        let sequence = expect_spec_array(element, &element_path, "map projection element")?;
        if sequence.is_empty() {
            return Err(make_spec_err(
                &element_path,
                "Invalid map projection element: expected [prop, name], [entry, key, expression] or [all]",
            ));
        }
        let tag = extract_string(&sequence[0], &element_path.index(0), "a string element tag")?;
        match tag.as_str() {
            "prop" => {
                check_spec_arity_bounded(
                    sequence,
                    &element_path,
                    "map projection element 'prop'",
                    2,
                    2,
                    "[prop, name]",
                )?;
                let name_path = element_path.index(1);
                let name = extract_string(&sequence[1], &name_path, "a string property name")?;
                crate::emitters::validate_map_key("map projection property", &name)
                    .map_err(|error| clause_error_at(&name_path, error))?;
                if !seen.insert(name.clone()) {
                    return Err(make_spec_err(
                        &name_path,
                        format!(
                            "Invalid map projection: duplicate output key {name:?}; each property and entry key may appear at most once"
                        ),
                    ));
                }
                parsed.push(MapProjectionElement::Property(name));
            }
            "entry" => {
                check_spec_arity_bounded(
                    sequence,
                    &element_path,
                    "map projection element 'entry'",
                    3,
                    3,
                    "[entry, key, expression]",
                )?;
                let key_path = element_path.index(1);
                let key = extract_string(&sequence[1], &key_path, "a string entry key")?;
                crate::emitters::validate_map_key("map projection key", &key)
                    .map_err(|error| clause_error_at(&key_path, error))?;
                if !seen.insert(key.clone()) {
                    return Err(make_spec_err(
                        &key_path,
                        format!(
                            "Invalid map projection: duplicate output key {key:?}; each property and entry key may appear at most once"
                        ),
                    ));
                }
                let expression = value_to_node_handle_with_alias(
                    builder,
                    &sequence[2],
                    depth + 1,
                    &element_path.index(2),
                    allow_alias,
                )?;
                parsed.push(MapProjectionElement::Entry { key, expression });
            }
            "all" => {
                check_spec_arity_bounded(
                    sequence,
                    &element_path,
                    "map projection element 'all'",
                    1,
                    1,
                    "[all]",
                )?;
                all_properties += 1;
                if all_properties > 1 {
                    return Err(make_spec_err(
                        &element_path,
                        "Invalid map projection: the `.*` selector may appear at most once",
                    ));
                }
                parsed.push(MapProjectionElement::AllProperties);
            }
            other => {
                return Err(make_spec_err(
                    &element_path.index(0),
                    format!(
                        "Unknown map projection element tag '{other}': expected 'prop', 'entry' or 'all'"
                    ),
                ));
            }
        }
    }
    Ok(builder.map_projection(target, parsed))
}

/// Validates the first item of an expression array and returns its tag.
#[inline(never)]
fn expression_tag(array: &[Value], path: &SpecPath) -> Result<String, SpecError> {
    if array.is_empty() {
        return Err(make_spec_err(
            path,
            format!(
                "Empty expression array: an expression array must start with a known expression tag. {EXPRESSION_ARRAY_HINT}"
            ),
        ));
    }
    let first = &array[0];
    let Some(tag) = first.as_str() else {
        let type_name = json_type_name(first);
        let rendered = match render_json_scalar(first) {
            Some(value) => format!("got {value} ({type_name})"),
            None => format!("got {type_name}"),
        };
        return Err(make_spec_err(
            path,
            format!(
                "Invalid expression array: the first element must be a known expression tag string, {rendered}. {EXPRESSION_ARRAY_HINT}"
            ),
        ));
    };
    if tag == "agg" {
        return Err(make_spec_err(
            path,
            "Invalid expression 'agg': aggregations are only valid as projection items in 'projections' or 'with_clauses[i].projections', not in where, order_by, set, function arguments or other expression positions. Write the aggregate as [\"agg\", variable, property, func, alias] or [\"agg\", expression, func, alias] in a projection list instead.",
        ));
    }
    if !is_known_expr_tag(tag) {
        return Err(make_spec_err(
            path,
            format!(
                "Unknown expression tag '{tag}': the first element of an expression array must be a known expression tag. {EXPRESSION_ARRAY_HINT}"
            ),
        ));
    }
    Ok(tag.to_string())
}

#[inline(never)]
fn handle_bin_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'bin'",
        4,
        4,
        "[bin, operator, left, right]",
    )?;
    let op_path = path.index(1);
    let op_str = extract_string(&array[1], &op_path, "a string operator")?;
    let op = parse_binary_op(&op_str).map_err(|message| make_spec_err(&op_path, message))?;
    let left = value_to_node_handle_with_alias(
        builder,
        &array[2],
        depth + 1,
        &path.index(2),
        allow_alias,
    )?;
    let right = value_to_node_handle_with_alias(
        builder,
        &array[3],
        depth + 1,
        &path.index(3),
        allow_alias,
    )?;
    Ok(builder.binary_expr(left, op, right))
}

#[inline(never)]
fn handle_unary_tuple(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    check_spec_arity_bounded(
        array,
        path,
        "expression 'unary'",
        3,
        3,
        "[unary, operator, operand]",
    )?;
    let op_path = path.index(1);
    let op_str = extract_string(&array[1], &op_path, "a string operator")?;
    let op = parse_unary_op(&op_str).map_err(|message| make_spec_err(&op_path, message))?;
    let operand = value_to_node_handle_with_alias(
        builder,
        &array[2],
        depth + 1,
        &path.index(2),
        allow_alias,
    )?;
    Ok(builder.unary_expr(op, operand))
}

#[inline(never)]
fn handle_expr_sequence(
    builder: &mut QueryBuilder,
    array: &[Value],
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    let tag = expression_tag(array, path)?;
    match tag.as_str() {
        "prop" => handle_prop_tuple(builder, array, path),
        "ident" => handle_ident_tuple(builder, array, path),
        "param" => handle_param_tuple(builder, array, path),
        "lit" => handle_lit_tuple(builder, array, path),
        "lit_date" | "lit_datetime" | "lit_localdatetime" | "lit_time" | "lit_localtime"
        | "lit_duration" => handle_lit_temporal_tuple(builder, array, path, tag.as_str()),
        "lit_point" => handle_lit_point_tuple(builder, array, path),
        "label" => handle_label_tuple(builder, array, path),
        "bin" => handle_bin_tuple(builder, array, depth, path, allow_alias),
        "unary" => handle_unary_tuple(builder, array, depth, path, allow_alias),
        "fn" => handle_fn_tuple(builder, array, depth, path, allow_alias),
        "case" => handle_case_tuple(builder, array, depth, path, allow_alias),
        "list_comp" => handle_list_comp_tuple(builder, array, depth, path, allow_alias),
        "pattern_comp" => handle_pattern_comp_tuple(builder, array, depth, path, allow_alias),
        "exists" => handle_exists_tuple(builder, array, depth, path),
        "count" => handle_count_tuple(builder, array, depth, path),
        "collect_subquery" => handle_collect_subquery_tuple(builder, array, depth, path),
        "list" => handle_list_literal_tuple(builder, array, depth, path, allow_alias),
        "map" => handle_map_literal_tuple(builder, array, depth, path, allow_alias),
        "map_proj" => handle_map_projection_tuple(builder, array, depth, path, allow_alias),
        "alias" => {
            if !allow_alias {
                return Err(make_spec_err(
                    path,
                    "Invalid expression 'alias': the alias wrapper is only accepted inside a projection item; write the inner expression directly here.",
                ));
            }
            check_spec_arity_bounded(
                array,
                path,
                "expression 'alias'",
                3,
                3,
                "[alias, expression, name]",
            )?;
            let _ = extract_string(&array[2], &path.index(2), "a string alias name")?;
            value_to_node_handle_in_projection(builder, &array[1], depth + 1, &path.index(1))
        }
        other => Err(make_spec_err(
            path,
            format!(
                "Unknown expression tag '{other}': the first element of an expression array must be a known expression tag. {EXPRESSION_ARRAY_HINT}"
            ),
        )),
    }
}

#[inline(never)]
fn handle_dict_expr(
    builder: &mut QueryBuilder,
    dict: &Map<String, Value>,
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    if let Some(version) = dict.get("spec_version") {
        let version_path = path.key("spec_version");
        let version = extract_u32(version, &version_path, "an integer major version")?;
        if version != SPEC_VERSION {
            return Err(make_spec_err(
                &version_path,
                format!(
                    "Unsupported expression spec_version: {version}. Supported major versions: {SPEC_VERSION}."
                ),
            ));
        }
    }
    validate_spec_revision(dict.get("spec_revision"), path, "The expression")?;
    if let Some(inner) = dict.get("expr") {
        reject_unknown_keys(
            dict,
            path,
            &["spec_version", "spec_revision", "expr"],
            "expression object",
        )?;
        return value_to_node_handle_with_alias(
            builder,
            inner,
            depth + 1,
            &path.key("expr"),
            allow_alias,
        );
    }
    Err(make_spec_err(
        path,
        "expected an object-wrapped expression with an 'expr' key; a nested query spec is only accepted by the 'exists', 'count', and 'pattern_comp' payloads. If you meant a map value, write it with the \"map\" expression tag: [\"map\", [[key, expression], ...]]",
    ))
}

#[inline(never)]
fn value_to_node_handle(
    builder: &mut QueryBuilder,
    val: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    value_to_node_handle_with_alias(builder, val, depth, path, false)
}

/// Parses an expression in a projection item, where an `["alias", ...]`
/// wrapper is allowed.
#[inline(never)]
fn value_to_node_handle_in_projection(
    builder: &mut QueryBuilder,
    val: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    value_to_node_handle_with_alias(builder, val, depth, path, true)
}

#[inline(never)]
fn value_to_node_handle_with_alias(
    builder: &mut QueryBuilder,
    val: &Value,
    depth: usize,
    path: &SpecPath,
    allow_alias: bool,
) -> Result<NodeHandle, SpecError> {
    if depth > MAX_AST_DEPTH {
        return Err(make_spec_err(
            path,
            format!(
                "Maximum AST expression recursion depth exceeded ({MAX_AST_DEPTH}). Query is too deeply nested.",
            ),
        ));
    }
    if let Some(dict) = val.as_object() {
        return handle_dict_expr(builder, dict, depth, path, allow_alias);
    }
    // In an expression position a JSON array is always a tagged expression:
    // there is no implicit literal-list spelling. The binary and unary tags get
    // a direct path so a deep operator chain recurses through two frames per
    // level instead of three, keeping the documented depth limit inside a
    // 1 MB caller stack.
    if let Some(array) = val.as_array() {
        match array.first().and_then(Value::as_str) {
            Some("bin") => return handle_bin_tuple(builder, array, depth, path, allow_alias),
            Some("unary") => return handle_unary_tuple(builder, array, depth, path, allow_alias),
            _ => return handle_expr_sequence(builder, array, depth, path, allow_alias),
        }
    }
    Err(make_spec_err(
        path,
        format!(
            "expected an expression (a tagged JSON array or an object-wrapped expression), got {}; write a scalar literal as [\"lit\", value]",
            json_type_name(val)
        ),
    ))
}

fn parse_direction(dir_str: &str) -> Result<Direction, String> {
    match dir_str {
        "outgoing" => Ok(Direction::Outgoing),
        "incoming" => Ok(Direction::Incoming),
        "undirected" => Ok(Direction::Undirected),
        "out" | "->" => Err(format!(
            "Invalid edge direction '{dir_str}': use \"outgoing\" instead of \"{dir_str}\"."
        )),
        "in" | "<-" => Err(format!(
            "Invalid edge direction '{dir_str}': use \"incoming\" instead of \"{dir_str}\"."
        )),
        "both" | "-" | "--" => Err(format!(
            "Invalid edge direction '{dir_str}': use \"undirected\" instead of \"{dir_str}\"."
        )),
        other => Err(format!(
            "Invalid edge direction '{other}'. Use 'outgoing', 'incoming', or 'undirected'; the spelling is case-sensitive."
        )),
    }
}

fn build_path_steps_into_builder(
    builder: &mut QueryBuilder,
    steps: &[Value],
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    for (idx, step) in steps.iter().enumerate() {
        let step_path = path.index(idx);
        let array = expect_spec_array(step, &step_path, "path step")?;
        let tag_path = step_path.index(0);
        let tag = extract_string(&array[0], &tag_path, "a string path step tag")?;
        match tag.as_str() {
            "node" => {
                check_spec_arity(
                    array,
                    &step_path,
                    "path step 'node'",
                    3,
                    "[node, variable, labels, properties?]",
                )?;
                reject_extra_step_items(
                    array,
                    &step_path,
                    "path step 'node'",
                    4,
                    "[node, variable, labels, properties]",
                )?;
                let var = extract_optional_string(
                    &array[1],
                    &step_path.index(1),
                    "a string or null variable",
                )?;
                let labels = parse_step_labels(
                    &array[2],
                    &step_path.index(2),
                    "path step 'node' labels",
                    "node label",
                )?;
                let properties = parse_step_properties(
                    builder,
                    array,
                    3,
                    depth,
                    &step_path,
                    "path step 'node'",
                )?;
                match (labels, properties.is_empty()) {
                    (StepLabels::Legacy(labels), true) => {
                        builder.node(var, labels);
                    }
                    (StepLabels::Legacy(labels), false) => {
                        builder.node_with_prop_exprs(var, labels, properties);
                    }
                    (StepLabels::Expression(expr), true) => {
                        builder.node_expr(var, expr);
                    }
                    (StepLabels::Expression(expr), false) => {
                        builder.node_expr_with_prop_exprs(var, expr, properties);
                    }
                }
            }
            "edge" => {
                check_spec_arity(
                    array,
                    &step_path,
                    "path step 'edge'",
                    3,
                    "[edge, direction, types, variable?, min_hops?, max_hops?, properties?]",
                )?;
                reject_extra_step_items(
                    array,
                    &step_path,
                    "path step 'edge'",
                    7,
                    "[edge, direction, types, variable, min_hops, max_hops, properties]",
                )?;
                let dir_path = step_path.index(1);
                let dir_str = extract_string(&array[1], &dir_path, "a string edge direction")?;
                let dir = parse_direction(&dir_str)
                    .map_err(|message| make_spec_err(&dir_path, message))?;
                let edge_types = parse_step_labels(
                    &array[2],
                    &step_path.index(2),
                    "path step 'edge' types",
                    "relationship type",
                )?;
                let var = match array.get(3) {
                    Some(item) => extract_optional_string(
                        item,
                        &step_path.index(3),
                        "a string or null variable",
                    )?,
                    None => None,
                };
                let min_hops = match array.get(4) {
                    Some(item) => extract_optional_u32(
                        item,
                        &step_path.index(4),
                        "a non-negative integer or null",
                    )?,
                    None => None,
                };
                let max_hops = match array.get(5) {
                    Some(item) => extract_max_hops(item, &step_path.index(5))?,
                    None => SpecMaxHops::Null,
                };
                let properties = parse_step_properties(
                    builder,
                    array,
                    6,
                    depth,
                    &step_path,
                    "path step 'edge'",
                )?;
                match (dir, edge_types, properties.is_empty()) {
                    (Direction::Outgoing, StepLabels::Legacy(types), true) => {
                        builder.to(types, var);
                    }
                    (Direction::Incoming, StepLabels::Legacy(types), true) => {
                        builder.from(types, var);
                    }
                    (Direction::Undirected, StepLabels::Legacy(types), true) => {
                        builder.edge(types, var);
                    }
                    (Direction::Outgoing, StepLabels::Legacy(types), false) => {
                        builder.to_with_prop_exprs(types, var, properties);
                    }
                    (Direction::Incoming, StepLabels::Legacy(types), false) => {
                        builder.from_with_prop_exprs(types, var, properties);
                    }
                    (Direction::Undirected, StepLabels::Legacy(types), false) => {
                        builder.edge_with_prop_exprs(types, var, properties);
                    }
                    (Direction::Outgoing, StepLabels::Expression(expr), true) => {
                        builder.to_expr(expr, var);
                    }
                    (Direction::Incoming, StepLabels::Expression(expr), true) => {
                        builder.from_expr(expr, var);
                    }
                    (Direction::Undirected, StepLabels::Expression(expr), true) => {
                        builder.edge_expr(expr, var);
                    }
                    (Direction::Outgoing, StepLabels::Expression(expr), false) => {
                        builder.to_expr_with_prop_exprs(expr, var, properties);
                    }
                    (Direction::Incoming, StepLabels::Expression(expr), false) => {
                        builder.from_expr_with_prop_exprs(expr, var, properties);
                    }
                    (Direction::Undirected, StepLabels::Expression(expr), false) => {
                        builder.edge_expr_with_prop_exprs(expr, var, properties);
                    }
                };
                match (min_hops, max_hops) {
                    (Some(min), SpecMaxHops::Exact(max)) => {
                        builder.hops_opt(Some(min), Some(max));
                    }
                    (Some(min), SpecMaxHops::Unbounded) => {
                        builder.hops_opt(Some(min), None);
                    }
                    (Some(min), SpecMaxHops::Null) => {
                        builder.hops_opt(Some(min), Some(min));
                    }
                    (None, SpecMaxHops::Exact(max)) => {
                        builder.hops_opt(Some(1), Some(max));
                    }
                    (None, SpecMaxHops::Unbounded) => {
                        builder.hops_opt(Some(1), None);
                    }
                    (None, SpecMaxHops::Null) => {}
                }
            }
            other => {
                return Err(make_spec_err(
                    &tag_path,
                    format!("Unknown path step tag: '{other}'. Expected 'node' or 'edge'."),
                ));
            }
        }
    }
    Ok(())
}

fn build_order_by_entry(
    builder: &mut QueryBuilder,
    item: &Value,
    depth: usize,
    path: &SpecPath,
    field: &str,
) -> Result<(), SpecError> {
    let array = expect_spec_array(item, path, field)?;
    check_spec_arity(
        array,
        path,
        field,
        2,
        "[variable, property, direction] or [expression, direction]",
    )?;
    let first = &array[0];
    if let Some(var) = first.as_str() {
        check_spec_arity_bounded(array, path, field, 3, 3, "[variable, property, direction]")?;
        let prop = extract_string(&array[1], &path.index(1), "a string property")?;
        let asc = parse_order_asc(&array[2], &path.index(2), field)?;
        builder.order_by_property(var, prop, asc);
    } else {
        check_spec_arity_bounded(array, path, field, 2, 2, "[expression, direction]")?;
        let expr = value_to_node_handle(builder, first, depth, &path.index(0))?;
        let asc = parse_order_asc(&array[1], &path.index(1), field)?;
        builder.order_by(expr, asc);
    }
    Ok(())
}

fn build_where_predicates(
    builder: &mut QueryBuilder,
    where_item: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    if let Some(array) = where_item.as_array() {
        if array.is_empty() {
            return Ok(());
        }
        let first = &array[0];
        if first.as_str().is_some() {
            let handle = value_to_node_handle(builder, where_item, depth, path)?;
            builder.where_expr(handle);
            return Ok(());
        }
        if first.is_object() || first.is_array() {
            for (idx, predicate) in array.iter().enumerate() {
                let predicate_path = path.index(idx);
                let handle = value_to_node_handle(builder, predicate, depth, &predicate_path)?;
                builder.where_expr(handle);
            }
            return Ok(());
        }
        let type_name = json_type_name(first);
        let rendered = match render_json_scalar(first) {
            Some(value) => format!("first element {value} ({type_name})"),
            None => format!("first element of type {type_name}"),
        };
        return Err(make_spec_err(
            path,
            format!(
                "Invalid 'where': a 'where' array must be one expression (starting with a string tag) or an array of expressions (starting with an array or object), got {rendered}. {EXPRESSION_ARRAY_HINT}"
            ),
        ));
    }
    let handle = value_to_node_handle(builder, where_item, depth, path)?;
    builder.where_expr(handle);
    Ok(())
}

/// Variable names in scope at one point of the emitted statement.
#[derive(Clone)]
struct SpecScope {
    names: HashSet<String>,
    valid_identifiers: bool,
}

impl Default for SpecScope {
    fn default() -> Self {
        Self {
            names: HashSet::new(),
            valid_identifiers: true,
        }
    }
}

impl SpecScope {
    fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    fn bind(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        if !crate::ident::is_plain_identifier(name) {
            if crate::ident::is_dotted_identifier(name) {
                self.names.insert(name.to_string());
                return;
            }
            self.valid_identifiers = false;
            return;
        }
        self.names.insert(name.to_string());
    }

    fn include(&mut self, other: &SpecScope) {
        self.names.extend(other.names.iter().cloned());
    }
}

/// Where a variable reference sits in the fixed emission order.
#[derive(Clone, Copy, Debug)]
enum ScopeClause {
    Match,
    LinearLet,
    LinearFilter,
    WithProjection { index: usize },
    WithWhere { index: usize, only_projected: bool },
    WithOrderBy { index: usize, only_projected: bool },
    Mutation,
    ProcedureCall,
    Return,
    RootOrderBy { only_projected: bool },
}

/// Names defined by later clauses, used to explain a forward reference.
#[derive(Default)]
struct ScopeHints {
    with_names: Vec<(usize, String)>,
    let_names: HashSet<String>,
    /// Pipeline item index when the caller validates one pipeline item.
    pipeline_item: Option<usize>,
}

impl ScopeHints {
    fn with_index_of(&self, name: &str) -> Option<usize> {
        self.with_names
            .iter()
            .find(|(_, projected)| projected == name)
            .map(|(index, _)| *index)
    }

    /// How to name a WITH clause in a diagnostic.
    fn with_ref(&self, index: usize) -> String {
        match self.pipeline_item {
            Some(_) => format!("pipeline[{index}].with"),
            None => format!("with_clauses[{index}]"),
        }
    }
}

/// Builds the `INVALID_SPEC` error for a variable that is not in scope.
fn missing_scope_var(
    path: &SpecPath,
    name: &str,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
) -> SpecError {
    let mut message = format!("variable '{name}' is not in scope here");
    match clause {
        ScopeClause::LinearLet | ScopeClause::LinearFilter => {
            if let Some(index) = hints.with_index_of(name) {
                let with_ref = hints.with_ref(index);
                message.push_str(&format!(
                    ": linear clauses are emitted before WITH clauses; move the reference into {with_ref}.where or {with_ref}.projections"
                ));
            } else if hints.let_names.contains(name) {
                message.push_str(": a linear 'let' binds its variable only from that entry onward");
            } else {
                message.push_str(
                    ": it is not bound by any preceding LOAD CSV, UNWIND, MATCH, linear let, or WITH projection",
                );
            }
        }
        ScopeClause::Match => {
            if hints.let_names.contains(name) {
                message.push_str(
                    ": MATCH clauses are emitted before linear clauses; bind the variable in a preceding WITH projection instead",
                );
            } else {
                message
                    .push_str(": it is not bound by any preceding LOAD CSV, UNWIND, or MATCH path");
            }
        }
        ScopeClause::WithProjection { index } => {
            let with_ref = hints.with_ref(index);
            message.push_str(&format!(
                ": {with_ref} projections can only read names bound by the preceding clauses; add it to an earlier WITH projection or a match path"
            ));
        }
        ScopeClause::WithWhere {
            index,
            only_projected,
        } => {
            let with_ref = hints.with_ref(index);
            if only_projected {
                message.push_str(&format!(
                    ": a WITH with DISTINCT or an aggregation only exposes the names it projects; add '{name}' to {with_ref}.projections or reference a projected alias"
                ));
            } else {
                message.push_str(&format!(
                    ": {with_ref}.where sees the names that clause projects and the names in scope before it; add '{name}' to {with_ref}.projections or reference a projected alias"
                ));
            }
        }
        ScopeClause::WithOrderBy {
            index,
            only_projected,
        } => {
            let with_ref = hints.with_ref(index);
            if only_projected {
                message.push_str(&format!(
                    ": a WITH with DISTINCT or an aggregation only exposes the names it projects; add '{name}' to {with_ref}.projections"
                ));
            } else {
                message.push_str(&format!(
                    ": {with_ref}.order_by cannot see '{name}' because the WITH neither projects it nor keeps it from before the WITH; add it to {with_ref}.projections"
                ));
            }
        }
        ScopeClause::Mutation => {
            if let Some(index) = last_with {
                let with_ref = hints.with_ref(index);
                message.push_str(&format!(
                    ": the last WITH clause ({with_ref}) does not project '{name}'; add it to that clause's projections"
                ));
            } else {
                message.push_str(": it is not bound by any preceding clause");
            }
        }
        ScopeClause::ProcedureCall => {
            message.push_str(
                ": a CALL argument can only read names bound by an earlier clause; pass a literal or a parameter, or move the CALL after the clause that binds it",
            );
        }
        ScopeClause::Return => {
            if let Some(index) = last_with {
                let with_ref = hints.with_ref(index);
                message.push_str(&format!(
                    ": the last WITH clause ({with_ref}) does not project '{name}'; add it to that clause's projections"
                ));
            } else {
                message.push_str(": it is not bound by any preceding clause");
            }
        }
        ScopeClause::RootOrderBy { only_projected } => {
            if only_projected {
                message.push_str(
                    ": a RETURN with DISTINCT or an aggregation only exposes the names it projects; reference a projected name",
                );
            } else if let Some(index) = last_with {
                let with_ref = hints.with_ref(index);
                message.push_str(&format!(
                    ": the last WITH clause ({with_ref}) does not project '{name}'; add it to that clause's projections"
                ));
            } else {
                message.push_str(": it is not bound by any preceding clause");
            }
        }
    }
    make_spec_err(path, message)
}

fn seq_tag(val: &Value) -> Option<(&Vec<Value>, &str)> {
    let sequence = val.as_array()?;
    let tag = sequence.first()?.as_str()?;
    Some((sequence, tag))
}

fn array_string(sequence: &[Value], index: usize) -> Option<String> {
    sequence
        .get(index)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn array_optional_string(sequence: &[Value], index: usize) -> Option<String> {
    match sequence.get(index) {
        Some(Value::String(string)) => Some(string.clone()),
        _ => None,
    }
}

/// True when an `agg` projection uses the 4-element expression form.
///
/// `["agg", expression, func, alias]` sits next to the legacy 5-element
/// `["agg", variable, property, func, alias]`; a malformed length is rejected
/// when the projection is built, so the scope helpers treat anything that is
/// not exactly four elements as the legacy form.
fn agg_is_expression_form(sequence: &[Value]) -> bool {
    sequence.len() == 4
}

fn agg_function_index(sequence: &[Value]) -> usize {
    if agg_is_expression_form(sequence) {
        2
    } else {
        3
    }
}

fn agg_alias_index(sequence: &[Value]) -> usize {
    if agg_is_expression_form(sequence) {
        3
    } else {
        4
    }
}

fn map_string(dict: &Map<String, Value>, key: &str) -> Option<String> {
    dict.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The names a projection introduces into the next clause.
#[derive(Default)]
struct ProjectionScope {
    projected: Vec<String>,
}

fn expression_projection_name(expression: &Value) -> Option<String> {
    let (sequence, tag) = seq_tag(expression)?;
    match tag {
        "alias" => array_string(sequence, 2),
        "ident" => array_string(sequence, 1),
        // `["prop", variable, ""]` is an older export of a bare variable.
        "prop" => match array_string(sequence, 2) {
            Some(property) if property.is_empty() => array_string(sequence, 1),
            other => other,
        },
        _ => None,
    }
}

/// Resolves the emitted column name of a Query Spec projection item.
///
/// Uses the same [`projection_column_name`] helper as the AST scope validator,
/// so a duplicate-output error names the column the emitters actually write.
fn spec_projection_column_name(item: &Value) -> Option<String> {
    if projection_spec_is_wildcard(item) {
        return None;
    }
    let (sequence, tag) = seq_tag(item)?;
    match tag {
        "field" => {
            let alias = array_optional_string(sequence, 3);
            if alias.is_some() {
                return projection_column_name(alias.as_deref(), None, None);
            }
            projection_column_name(
                None,
                array_string(sequence, 1).as_deref(),
                array_string(sequence, 2).as_deref(),
            )
        }
        "agg" => projection_column_name(
            array_optional_string(sequence, agg_alias_index(sequence)).as_deref(),
            None,
            None,
        ),
        "expr" => {
            let alias = array_optional_string(sequence, 2);
            if alias.is_some() {
                return projection_column_name(alias.as_deref(), None, None);
            }
            spec_expression_column_name(sequence.get(1)?)
        }
        _ => None,
    }
}

fn spec_expression_column_name(expression: &Value) -> Option<String> {
    let (sequence, tag) = seq_tag(expression)?;
    match tag {
        "ident" => projection_column_name(None, array_string(sequence, 1).as_deref(), None),
        "prop" => projection_column_name(
            None,
            array_string(sequence, 1).as_deref(),
            array_string(sequence, 2).as_deref(),
        ),
        "alias" => projection_column_name(array_string(sequence, 2).as_deref(), None, None),
        _ => None,
    }
}

/// True when a projection item is the wildcard, including the older
/// `["expr", ["ident", "*"], alias|null]`, `["expr", ["prop", "*", ""], alias|null]`,
/// and `["field", "*", "", null]` spellings that the importer maps to the
/// same first-class item. A top-level `["ident", "*"]` / `["prop", "*", ""]`
/// is not a projection tag and stays an unknown tag.
fn projection_spec_is_wildcard(item: &Value) -> bool {
    let Some((sequence, tag)) = seq_tag(item) else {
        return false;
    };
    match tag {
        "wildcard" => true,
        "field" => {
            array_string(sequence, 1).as_deref() == Some("*")
                && array_string(sequence, 2).is_none_or(|property| property.is_empty())
        }
        "expr" => sequence
            .get(1)
            .is_some_and(expression_spec_is_wildcard_identifier),
        _ => false,
    }
}

fn expression_spec_is_wildcard_identifier(expression: &Value) -> bool {
    let Some((sequence, tag)) = seq_tag(expression) else {
        return false;
    };
    match tag {
        "ident" => array_string(sequence, 1).as_deref() == Some("*"),
        "prop" => {
            array_string(sequence, 1).as_deref() == Some("*")
                && array_string(sequence, 2).is_none_or(|property| property.is_empty())
        }
        _ => false,
    }
}

fn projection_scope_outputs(item: &Value) -> ProjectionScope {
    let mut outputs = ProjectionScope::default();
    if projection_spec_is_wildcard(item) {
        return outputs;
    }
    let Some((sequence, tag)) = seq_tag(item) else {
        return outputs;
    };
    match tag {
        "field" => match array_optional_string(sequence, 3) {
            Some(alias) => outputs.projected.push(alias),
            None => match array_string(sequence, 2) {
                Some(prop) if !prop.is_empty() => outputs.projected.push(prop),
                // `["field", var, ""]` projects the bare variable `var`.
                Some(_) => {
                    if let Some(variable) = array_string(sequence, 1) {
                        outputs.projected.push(variable);
                    }
                }
                None => {}
            },
        },
        "agg" => {
            if let Some(alias) = array_optional_string(sequence, agg_alias_index(sequence)) {
                outputs.projected.push(alias);
            }
        }
        "expr" => {
            if let Some(alias) = array_optional_string(sequence, 2) {
                outputs.projected.push(alias);
            }
            if let Some(expression) = sequence.get(1)
                && outputs.projected.is_empty()
                && let Some(name) = expression_projection_name(expression)
            {
                outputs.projected.push(name);
            }
        }
        _ => {}
    }
    outputs
}

/// True when a projection expression spec is exactly a bare variable.
///
/// `["prop", variable, ""]` is the export form of a property access with an
/// empty property, which the emitters render as the bare variable.
fn expression_spec_is_bare_identifier(expression: &Value) -> bool {
    let Some((sequence, tag)) = seq_tag(expression) else {
        return false;
    };
    match tag {
        "ident" => true,
        "prop" => array_string(sequence, 2).is_some_and(|property| property.is_empty()),
        _ => false,
    }
}

/// True when a projection item projects a bare variable or the wildcard rather
/// than an expression that must be aliased.
fn with_projection_is_bare_variable(item: &Value) -> bool {
    if projection_spec_is_wildcard(item) {
        return true;
    }
    let Some((sequence, tag)) = seq_tag(item) else {
        return false;
    };
    match tag {
        "expr" => sequence
            .get(1)
            .map(expression_spec_is_bare_identifier)
            .unwrap_or(false),
        // `["field", var, ""]` renders as the bare variable `var`.
        "field" => array_string(sequence, 2).is_some_and(|property| property.is_empty()),
        _ => false,
    }
}

/// True when a WITH projection carries an explicit alias or an alias wrapper.
fn with_projection_has_alias(item: &Value, path: &SpecPath) -> Result<bool, SpecError> {
    let Some((sequence, tag)) = seq_tag(item) else {
        return Ok(true);
    };
    match tag {
        "field" => Ok(array_optional_string(sequence, 3).is_some()),
        "agg" => Ok(array_optional_string(sequence, agg_alias_index(sequence)).is_some()),
        "expr" => {
            if array_optional_string(sequence, 2).is_some() {
                return Ok(true);
            }
            let Some(expression) = sequence.get(1) else {
                return Ok(true);
            };
            Ok(extract_alias_from_expr_spec(expression, path)?.is_some())
        }
        _ => Ok(true),
    }
}

fn render_expression_spec(expression: &Value) -> String {
    let Some((sequence, tag)) = seq_tag(expression) else {
        return "expression".to_string();
    };
    match tag {
        "ident" => array_string(sequence, 1).unwrap_or_else(|| "expression".to_string()),
        "prop" => match (array_string(sequence, 1), array_string(sequence, 2)) {
            (Some(variable), Some(property)) => format!("{variable}.{property}"),
            _ => "expression".to_string(),
        },
        "alias" => sequence
            .get(1)
            .map(render_expression_spec)
            .unwrap_or_else(|| "expression".to_string()),
        "fn" => match array_string(sequence, 1) {
            Some(name) => format!("{name}(...)"),
            None => "expression".to_string(),
        },
        "lit" => sequence
            .get(1)
            .and_then(render_json_scalar)
            .unwrap_or_else(|| "expression".to_string()),
        "lit_date" | "lit_datetime" | "lit_localdatetime" | "lit_time" | "lit_localtime"
        | "lit_duration" => array_string(sequence, 1)
            .map(|value| format!("{tag}({value})"))
            .unwrap_or_else(|| "expression".to_string()),
        "lit_point" => "point(...)".to_string(),
        "label" => match array_string(sequence, 1) {
            Some(variable) => format!("{variable}:<label>"),
            None => "expression".to_string(),
        },
        _ => "expression".to_string(),
    }
}

fn render_with_projection(item: &Value) -> String {
    let Some((sequence, tag)) = seq_tag(item) else {
        return "expression".to_string();
    };
    match tag {
        "field" => match (array_string(sequence, 1), array_string(sequence, 2)) {
            (Some(variable), Some(property)) => format!("{variable}.{property}"),
            _ => "expression".to_string(),
        },
        "wildcard" => "*".to_string(),
        "agg" => {
            let function = array_string(sequence, agg_function_index(sequence))
                .unwrap_or_else(|| "agg".to_string());
            if agg_is_expression_form(sequence) {
                let target = sequence
                    .get(1)
                    .map(render_expression_spec)
                    .unwrap_or_else(|| "expression".to_string());
                return format!("{function}({target})");
            }
            let target = match (array_string(sequence, 1), array_string(sequence, 2)) {
                (Some(variable), Some(property)) if !property.is_empty() && property != "*" => {
                    format!("{variable}.{property}")
                }
                (Some(variable), _) => variable,
                _ => "expression".to_string(),
            };
            format!("{function}({target})")
        }
        "expr" => sequence
            .get(1)
            .map(render_expression_spec)
            .unwrap_or_else(|| "expression".to_string()),
        _ => "expression".to_string(),
    }
}

/// A WITH projection that is not a bare variable must name its output column.
fn validate_with_projection_alias(item: &Value, path: &SpecPath) -> Result<(), SpecError> {
    if with_projection_is_bare_variable(item) || with_projection_has_alias(item, path)? {
        return Ok(());
    }
    let rendered = render_with_projection(item);
    Err(make_spec_err(
        path,
        format!(
            "WITH projection `{rendered}` needs an alias (for example `{rendered} AS name`); only a bare variable may be projected without one"
        ),
    ))
}

/// True when a spec object's boolean flag is present and true.
fn dict_flag_is_true(dict: &Map<String, Value>, key: &str) -> bool {
    dict.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// True when a projection list contains an aggregate projection item.
fn projections_contain_aggregation(projections: &Value) -> bool {
    let Some(items) = projections.as_array() else {
        return false;
    };
    items
        .iter()
        .any(|item| seq_tag(item).is_some_and(|(_, tag)| tag == "agg"))
}

/// Unwraps `{"expr": ...}` objects and `["alias", expression, name]` arrays so
/// two expression specs can be compared by their emitted expression.
fn unwrap_expression_spec(value: &Value) -> &Value {
    let mut current = value;
    loop {
        if let Some(dict) = current.as_object() {
            if let Some(inner) = dict.get("expr") {
                current = inner;
                continue;
            }
            break;
        }
        let Some((sequence, tag)) = seq_tag(current) else {
            break;
        };
        if tag != "alias" {
            break;
        }
        let Some(inner) = sequence.get(1) else {
            break;
        };
        current = inner;
    }
    current
}

fn expression_is_ident_named(expression: &Value, name: &str) -> bool {
    let expression = unwrap_expression_spec(expression);
    let Some((sequence, "ident")) = seq_tag(expression) else {
        return false;
    };
    array_string(sequence, 1).as_deref() == Some(name)
}

fn expression_is_property_named(expression: &Value, variable: &str, property: &str) -> bool {
    let expression = unwrap_expression_spec(expression);
    let Some((sequence, "prop")) = seq_tag(expression) else {
        return false;
    };
    array_string(sequence, 1).as_deref() == Some(variable)
        && array_string(sequence, 2).as_deref() == Some(property)
}

fn aggregate_target_matches(
    variable: &str,
    property: &str,
    argument: &Value,
    depth: usize,
) -> bool {
    if depth > MAX_AST_DEPTH {
        return false;
    }
    if property == "*" || property.is_empty() {
        expression_is_ident_named(argument, variable)
    } else {
        expression_is_property_named(argument, variable, property)
    }
}

/// Structural equality for expression specs, ignoring alias wrappers and
/// comparing function names without regard to case.
fn expression_specs_equivalent(left: &Value, right: &Value, depth: usize) -> bool {
    if depth > MAX_AST_DEPTH {
        return false;
    }
    let left = unwrap_expression_spec(left);
    let right = unwrap_expression_spec(right);
    if left == right {
        return true;
    }
    let (Some((left_sequence, left_tag)), Some((right_sequence, right_tag))) =
        (seq_tag(left), seq_tag(right))
    else {
        return false;
    };
    if left_tag != right_tag {
        return false;
    }
    match left_tag {
        "bin" => {
            array_string(left_sequence, 1) == array_string(right_sequence, 1)
                && [2, 3].into_iter().all(|index| {
                    match (left_sequence.get(index), right_sequence.get(index)) {
                        (Some(left_child), Some(right_child)) => {
                            expression_specs_equivalent(left_child, right_child, depth + 1)
                        }
                        _ => false,
                    }
                })
        }
        "unary" => {
            array_string(left_sequence, 1) == array_string(right_sequence, 1)
                && left_sequence.get(2).zip(right_sequence.get(2)).is_some_and(
                    |(left_operand, right_operand)| {
                        expression_specs_equivalent(left_operand, right_operand, depth + 1)
                    },
                )
        }
        "fn" => {
            let (Some(left_name), Some(right_name)) = (
                array_string(left_sequence, 1),
                array_string(right_sequence, 1),
            ) else {
                return false;
            };
            if !left_name.eq_ignore_ascii_case(&right_name) {
                return false;
            }
            let (Some(left_arguments), Some(right_arguments)) = (
                left_sequence.get(2).and_then(Value::as_array),
                right_sequence.get(2).and_then(Value::as_array),
            ) else {
                return false;
            };
            left_arguments.len() == right_arguments.len()
                && left_arguments.iter().zip(right_arguments.iter()).all(
                    |(left_argument, right_argument)| {
                        expression_specs_equivalent(left_argument, right_argument, depth + 1)
                    },
                )
        }
        "list" => {
            let (Some(left_items), Some(right_items)) = (
                left_sequence.get(1).and_then(Value::as_array),
                right_sequence.get(1).and_then(Value::as_array),
            ) else {
                return false;
            };
            left_items.len() == right_items.len()
                && left_items
                    .iter()
                    .zip(right_items.iter())
                    .all(|(left_item, right_item)| {
                        expression_specs_equivalent(left_item, right_item, depth + 1)
                    })
        }
        "label" => {
            left_sequence.get(1) == right_sequence.get(1)
                && left_sequence.get(2) == right_sequence.get(2)
        }
        _ => false,
    }
}

/// True when an ORDER BY/WHERE expression repeats a projection of a `DISTINCT`
/// or aggregating clause, either exactly or as a sub-expression.
fn projection_matches_expression(expression: &Value, item: &Value, depth: usize) -> bool {
    if depth > MAX_AST_DEPTH {
        return false;
    }
    let expression = unwrap_expression_spec(expression);
    let Some((sequence, tag)) = seq_tag(item) else {
        return false;
    };
    match tag {
        "field" => {
            let (Some(variable), Some(property)) =
                (array_string(sequence, 1), array_string(sequence, 2))
            else {
                return false;
            };
            if property.is_empty() {
                expression_is_ident_named(expression, &variable)
            } else {
                expression_is_property_named(expression, &variable, &property)
            }
        }
        "agg" => {
            if agg_is_expression_form(sequence) {
                // The 4-element form repeats the aggregate function call over
                // the projected expression; an ORDER BY may name the projected
                // alias instead. Mirror the AST matcher: the function has to
                // match, and distinct aggregates have no function-call spelling.
                let Some(function) = array_string(sequence, 2) else {
                    return false;
                };
                if function == "count_distinct" || function == "collect_distinct" {
                    return false;
                }
                let Some((expression_sequence, "fn")) = seq_tag(expression) else {
                    return false;
                };
                let Some(name) = array_string(expression_sequence, 1) else {
                    return false;
                };
                if !name.eq_ignore_ascii_case(&function) {
                    return false;
                }
                let Some(arguments) = expression_sequence.get(2).and_then(Value::as_array) else {
                    return false;
                };
                return arguments.len() == 1
                    && sequence.get(1).is_some_and(|target| {
                        expression_specs_equivalent(&arguments[0], target, depth + 1)
                    });
            }
            let (Some(variable), Some(property), Some(function)) = (
                array_string(sequence, 1),
                array_string(sequence, 2),
                array_string(sequence, 3),
            ) else {
                return false;
            };
            // `COUNT(DISTINCT x)` and `COLLECT(DISTINCT x)` have no
            // function-call expression spelling, so an ORDER BY cannot repeat
            // them as an expression.
            if function == "count_distinct" || function == "collect_distinct" {
                return false;
            }
            let Some((expression_sequence, "fn")) = seq_tag(expression) else {
                return false;
            };
            let Some(name) = array_string(expression_sequence, 1) else {
                return false;
            };
            if !name.eq_ignore_ascii_case(&function) {
                return false;
            }
            let Some(arguments) = expression_sequence.get(2).and_then(Value::as_array) else {
                return false;
            };
            arguments.len() == 1
                && aggregate_target_matches(&variable, &property, &arguments[0], depth + 1)
        }
        "expr" => sequence
            .get(1)
            .is_some_and(|inner| expression_specs_equivalent(expression, inner, depth + 1)),
        _ => false,
    }
}

/// True when an expression spec can be evaluated from the projected columns
/// alone. Mirrors `scope::ScopeValidator::expression_is_derivable`.
fn expression_is_derivable(
    expression: &Value,
    projections: &[Value],
    scope: &SpecScope,
    depth: usize,
) -> bool {
    if depth > MAX_AST_DEPTH {
        return true;
    }
    let expression = unwrap_expression_spec(expression);
    if projections
        .iter()
        .any(|item| projection_matches_expression(expression, item, depth))
    {
        return true;
    }
    let Some((sequence, tag)) = seq_tag(expression) else {
        return false;
    };
    match tag {
        "ident" => array_string(sequence, 1).is_some_and(|name| scope.contains(&name)),
        "prop" => array_string(sequence, 1).is_some_and(|variable| scope.contains(&variable)),
        "label" => array_string(sequence, 1).is_some_and(|variable| scope.contains(&variable)),
        "param" | "lit" => true,
        "lit_date" | "lit_datetime" | "lit_localdatetime" | "lit_time" | "lit_localtime"
        | "lit_duration" | "lit_point" => true,
        "bin" => sequence
            .get(2)
            .zip(sequence.get(3))
            .is_some_and(|(left, right)| {
                expression_is_derivable(left, projections, scope, depth + 1)
                    && expression_is_derivable(right, projections, scope, depth + 1)
            }),
        "unary" => sequence
            .get(2)
            .is_some_and(|operand| expression_is_derivable(operand, projections, scope, depth + 1)),
        "fn" => sequence
            .get(2)
            .and_then(Value::as_array)
            .is_none_or(|arguments| {
                arguments.iter().all(|argument| {
                    expression_is_derivable(argument, projections, scope, depth + 1)
                })
            }),
        "list" => sequence
            .get(1)
            .and_then(Value::as_array)
            .is_none_or(|items| {
                items
                    .iter()
                    .all(|item| expression_is_derivable(item, projections, scope, depth + 1))
            }),
        "case" => {
            let operand_ok = sequence.get(1).is_none_or(|operand| {
                operand.is_null() || expression_is_derivable(operand, projections, scope, depth + 1)
            });
            let branches_ok = sequence
                .get(2)
                .and_then(Value::as_array)
                .is_none_or(|branches| {
                    branches.iter().all(|branch| {
                        branch.as_array().is_none_or(|pair| {
                            pair.iter().all(|child| {
                                expression_is_derivable(child, projections, scope, depth + 1)
                            })
                        })
                    })
                });
            let else_ok = sequence.get(3).is_none_or(|else_branch| {
                else_branch.is_null()
                    || expression_is_derivable(else_branch, projections, scope, depth + 1)
            });
            operand_ok && branches_ok && else_ok
        }
        _ => false,
    }
}

/// True when an ORDER BY entry is derivable from the projected columns.
fn order_entry_is_derivable(
    entry: &Value,
    projections: &[Value],
    scope: &SpecScope,
    depth: usize,
) -> bool {
    let Some(sequence) = entry.as_array() else {
        return false;
    };
    let Some(first) = sequence.first() else {
        return false;
    };
    let Some(variable) = first.as_str() else {
        return expression_is_derivable(first, projections, scope, depth);
    };
    if scope.contains(variable) {
        return true;
    }
    let Some(property) = array_string(sequence, 1) else {
        return false;
    };
    projections.iter().any(|item| {
        let Some((item_sequence, tag)) = seq_tag(item) else {
            return false;
        };
        match tag {
            "field" => {
                array_string(item_sequence, 1).as_deref() == Some(variable)
                    && array_string(item_sequence, 2).as_deref() == Some(property.as_str())
            }
            "expr" => item_sequence
                .get(1)
                .is_some_and(|inner| expression_is_property_named(inner, variable, &property)),
            _ => false,
        }
    })
}

#[inline(never)]
fn collect_scope_hints(spec: &Map<String, Value>, keys: &ScopeKeys) -> ScopeHints {
    let mut hints = ScopeHints {
        pipeline_item: keys.pipeline_item,
        ..ScopeHints::default()
    };
    if let Some(with_item) = spec.get(keys.with_clauses)
        && let Some(with_sequence) = with_item.as_array()
    {
        for (index, item) in with_sequence.iter().enumerate() {
            let Some(with_dict) = item.as_object() else {
                continue;
            };
            let Some(projections) = with_dict.get("projections") else {
                continue;
            };
            let Some(projection_sequence) = projections.as_array() else {
                continue;
            };
            for projection in projection_sequence {
                for name in projection_scope_outputs(projection).projected {
                    hints.with_names.push((index, name));
                }
            }
        }
    }
    if let Some(linear_item) = spec.get(keys.linear_clauses)
        && let Some(linear_sequence) = linear_item.as_array()
    {
        for item in linear_sequence {
            let Some((sequence, tag)) = seq_tag(item) else {
                continue;
            };
            if tag == "let"
                && let Some(name) = array_string(sequence, 1)
            {
                hints.let_names.insert(name);
            }
        }
    }
    hints
}

fn ensure_in_scope(
    name: &str,
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
) -> Result<(), SpecError> {
    if name.is_empty()
        || !scope.valid_identifiers
        || !crate::ident::is_plain_identifier(name)
        || scope.contains(name)
    {
        return Ok(());
    }
    Err(missing_scope_var(path, name, clause, last_with, hints))
}

/// A scope gate for a WITH or RETURN that exposes only its projected names.
#[derive(Clone, Copy)]
struct ScopeGate<'a> {
    last_with: Option<usize>,
    projections: Option<&'a [Value]>,
}

#[inline(never)]
fn validate_where_scope(
    where_item: &Value,
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    hints: &ScopeHints,
    gate: ScopeGate<'_>,
    depth: usize,
) -> Result<(), SpecError> {
    let covered = |predicate: &Value| {
        gate.projections.is_some_and(|projections| {
            expression_is_derivable(predicate, projections, scope, depth)
        })
    };
    if let Some(sequence) = where_item.as_array() {
        if sequence.is_empty() {
            return Ok(());
        }
        let first = &sequence[0];
        if first.as_str().is_some() {
            if covered(where_item) {
                return Ok(());
            }
            return validate_expr_scope(
                where_item,
                path,
                scope,
                clause,
                gate.last_with,
                hints,
                depth,
            );
        }
        if first.is_object() || first.is_array() {
            for (index, predicate) in sequence.iter().enumerate() {
                if covered(predicate) {
                    continue;
                }
                validate_expr_scope(
                    predicate,
                    &path.index(index),
                    scope,
                    clause,
                    gate.last_with,
                    hints,
                    depth,
                )?;
            }
        }
        return Ok(());
    }
    if covered(where_item) {
        return Ok(());
    }
    validate_expr_scope(
        where_item,
        path,
        scope,
        clause,
        gate.last_with,
        hints,
        depth,
    )
}

#[inline(never)]
fn validate_order_by_scope(
    entry: &Value,
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    hints: &ScopeHints,
    gate: ScopeGate<'_>,
    depth: usize,
) -> Result<(), SpecError> {
    let Some(sequence) = entry.as_array() else {
        return Ok(());
    };
    let Some(first) = sequence.first() else {
        return Ok(());
    };
    if gate
        .projections
        .is_some_and(|projections| order_entry_is_derivable(entry, projections, scope, depth))
    {
        return Ok(());
    }
    if let Some(variable) = first.as_str() {
        return ensure_in_scope(
            variable,
            &path.index(0),
            scope,
            clause,
            gate.last_with,
            hints,
        );
    }
    validate_expr_scope(
        first,
        &path.index(0),
        scope,
        clause,
        gate.last_with,
        hints,
        depth,
    )
}

/// Validates one projection item and returns the names it introduces.
#[inline(never)]
/// True when a wildcard projection spec carries an alias.
fn wildcard_spec_has_alias(item: &Value, path: &SpecPath) -> Result<bool, SpecError> {
    let Some((sequence, tag)) = seq_tag(item) else {
        return Ok(false);
    };
    match tag {
        "wildcard" => Ok(false),
        "field" => Ok(array_optional_string(sequence, 3).is_some()),
        "expr" => with_projection_has_alias(item, path),
        _ => Ok(false),
    }
}

fn validate_projection_item_scope(
    item: &Value,
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<ProjectionScope, SpecError> {
    let outputs = projection_scope_outputs(item);
    if projection_spec_is_wildcard(item) {
        if wildcard_spec_has_alias(item, path)? {
            return Err(make_spec_err(
                path,
                "the wildcard projection '*' cannot have an alias; project the wildcard on its own as [\"wildcard\"] and add computed columns as separate items",
            ));
        }
        return Ok(outputs);
    }
    let Some((sequence, tag)) = seq_tag(item) else {
        return Ok(outputs);
    };
    match tag {
        "wildcard" => {}
        "field" => {
            if let Some(variable) = array_string(sequence, 1) {
                ensure_in_scope(&variable, &path.index(1), scope, clause, last_with, hints)?;
            }
        }
        "agg" => {
            if agg_is_expression_form(sequence) {
                if let Some(expression) = sequence.get(1) {
                    validate_expr_scope(
                        expression,
                        &path.index(1),
                        scope,
                        clause,
                        last_with,
                        hints,
                        depth,
                    )?;
                }
            } else if let Some(variable) = array_string(sequence, 1) {
                ensure_in_scope(&variable, &path.index(1), scope, clause, last_with, hints)?;
            }
        }
        "expr" => {
            if let Some(expression) = sequence.get(1) {
                validate_expr_scope(
                    expression,
                    &path.index(1),
                    scope,
                    clause,
                    last_with,
                    hints,
                    depth,
                )?;
            }
        }
        _ => {}
    }
    Ok(outputs)
}

#[inline(never)]
fn validate_path_steps_scope(
    steps: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<Vec<String>, SpecError> {
    let mut bound = Vec::new();
    for step in steps {
        let Some((sequence, tag)) = seq_tag(step) else {
            continue;
        };
        let variable = match tag {
            "node" => array_optional_string(sequence, 1),
            "edge" => array_optional_string(sequence, 3),
            _ => None,
        };
        if let Some(variable) = variable {
            bound.push(variable);
        }
    }

    let mut local = scope.clone();
    for name in &bound {
        local.bind(name);
    }

    for (index, step) in steps.iter().enumerate() {
        let step_path = path.index(index);
        let Some((sequence, tag)) = seq_tag(step) else {
            continue;
        };
        let properties_index = match tag {
            "node" => 3,
            "edge" => 6,
            _ => continue,
        };
        let Some(properties) = sequence.get(properties_index) else {
            continue;
        };
        let Some(properties) = properties.as_object() else {
            continue;
        };
        let properties_path = step_path.index(properties_index);
        for (key, value) in properties {
            validate_expr_scope(
                value,
                &properties_path.key(key),
                &local,
                clause,
                last_with,
                hints,
                depth,
            )?;
        }
    }
    Ok(bound)
}

#[inline(never)]
fn validate_subquery_scope(
    spec: &Map<String, Value>,
    path: &SpecPath,
    parent_scope: &SpecScope,
    depth: usize,
) -> Result<(), SpecError> {
    let mut child = parent_scope.clone();
    validate_spec_scope_inner(
        spec,
        path,
        &mut child,
        depth + 1,
        &ScopeKeys::default(),
        None,
    )
}

#[inline(never)]
fn validate_expr_scope(
    val: &Value,
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if depth > MAX_AST_DEPTH {
        return Ok(());
    }
    if let Some(dict) = val.as_object() {
        if let Some(inner) = dict.get("expr") {
            return validate_expr_scope(
                inner,
                &path.key("expr"),
                scope,
                clause,
                last_with,
                hints,
                depth + 1,
            );
        }
        return Ok(());
    }
    let Some((sequence, tag)) = seq_tag(val) else {
        return Ok(());
    };
    match tag {
        "ident" | "prop" => {
            if let Some(name) = array_string(sequence, 1) {
                ensure_in_scope(&name, &path.index(1), scope, clause, last_with, hints)?;
            }
            Ok(())
        }
        "label" => {
            if let Some(name) = array_string(sequence, 1) {
                ensure_in_scope(&name, &path.index(1), scope, clause, last_with, hints)?;
            }
            Ok(())
        }
        "param" | "lit" => Ok(()),
        "lit_date" | "lit_datetime" | "lit_localdatetime" | "lit_time" | "lit_localtime"
        | "lit_duration" | "lit_point" => Ok(()),
        "bin" => validate_expr_scope_bin(sequence, path, scope, clause, last_with, hints, depth),
        "unary" => {
            validate_expr_scope_unary(sequence, path, scope, clause, last_with, hints, depth)
        }
        "fn" => validate_expr_scope_fn(sequence, path, scope, clause, last_with, hints, depth),
        "case" => validate_expr_scope_case(sequence, path, scope, clause, last_with, hints, depth),
        "list" => validate_expr_scope_list(sequence, path, scope, clause, last_with, hints, depth),
        "list_comp" => {
            validate_expr_scope_list_comp(sequence, path, scope, clause, last_with, hints, depth)
        }
        "pattern_comp" => {
            validate_expr_scope_pattern_comp(sequence, path, scope, clause, last_with, hints, depth)
        }
        "exists" | "count" => {
            validate_expr_scope_subquery(sequence, path, scope, clause, last_with, hints, depth)
        }
        "alias" => {
            validate_expr_scope_alias(sequence, path, scope, clause, last_with, hints, depth)
        }
        _ => Ok(()),
    }
}

#[inline(never)]
fn validate_expr_scope_bin(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    for index in [2, 3] {
        if let Some(child) = sequence.get(index) {
            validate_expr_scope(
                child,
                &path.index(index),
                scope,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_unary(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if let Some(operand) = sequence.get(2) {
        validate_expr_scope(
            operand,
            &path.index(2),
            scope,
            clause,
            last_with,
            hints,
            depth + 1,
        )?;
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_fn(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if let Some(arguments) = sequence.get(2)
        && let Some(arguments) = arguments.as_array()
    {
        let arguments_path = path.index(2);
        for (index, argument) in arguments.iter().enumerate() {
            validate_expr_scope(
                argument,
                &arguments_path.index(index),
                scope,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_case(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    for index in [1, 3] {
        if let Some(child) = sequence.get(index)
            && !child.is_null()
        {
            validate_expr_scope(
                child,
                &path.index(index),
                scope,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    if let Some(branches) = sequence.get(2)
        && let Some(branches) = branches.as_array()
    {
        let branches_path = path.index(2);
        for (index, branch) in branches.iter().enumerate() {
            let branch_path = branches_path.index(index);
            let Some(branch) = branch.as_array() else {
                continue;
            };
            for position in [0, 1] {
                if let Some(child) = branch.get(position) {
                    validate_expr_scope(
                        child,
                        &branch_path.index(position),
                        scope,
                        clause,
                        last_with,
                        hints,
                        depth + 1,
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_list(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if let Some(items) = sequence.get(1)
        && let Some(items) = items.as_array()
    {
        let items_path = path.index(1);
        for (index, item) in items.iter().enumerate() {
            validate_expr_scope(
                item,
                &items_path.index(index),
                scope,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_list_comp(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if let Some(list_expression) = sequence.get(2) {
        validate_expr_scope(
            list_expression,
            &path.index(2),
            scope,
            clause,
            last_with,
            hints,
            depth + 1,
        )?;
    }
    let mut local = scope.clone();
    if let Some(variable) = array_string(sequence, 1) {
        local.bind(&variable);
    }
    for index in [3, 4] {
        if let Some(child) = sequence.get(index)
            && !child.is_null()
        {
            validate_expr_scope(
                child,
                &path.index(index),
                &local,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_pattern_comp(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    let mut local = scope.clone();
    if let Some(path_steps) = sequence.get(1)
        && let Some(path_steps) = path_steps.as_array()
    {
        let bound = validate_path_steps_scope(
            path_steps,
            &path.index(1),
            scope,
            clause,
            last_with,
            hints,
            depth + 1,
        )?;
        for name in bound {
            local.bind(&name);
        }
    }
    for index in [2, 3] {
        if let Some(child) = sequence.get(index)
            && !child.is_null()
        {
            validate_expr_scope(
                child,
                &path.index(index),
                &local,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_subquery(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if let Some(payload) = sequence.get(1) {
        if let Some(dict) = payload.as_object() {
            validate_subquery_scope(dict, &path.index(1), scope, depth)?;
        } else if let Some(path_steps) = payload.as_array() {
            validate_path_steps_scope(
                path_steps,
                &path.index(1),
                scope,
                clause,
                last_with,
                hints,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

#[inline(never)]
fn validate_expr_scope_alias(
    sequence: &[Value],
    path: &SpecPath,
    scope: &SpecScope,
    clause: ScopeClause,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    if let Some(inner) = sequence.get(1) {
        validate_expr_scope(
            inner,
            &path.index(1),
            scope,
            clause,
            last_with,
            hints,
            depth + 1,
        )?;
    }
    Ok(())
}

/// Clause key names used while walking a spec's variable scope.
///
/// The legacy flat document stores each clause kind under its own top-level key.
/// A pipeline item is a single-key object, so the consumer validates one item at
/// a time and needs the item's own key for the diagnostic path while the
/// synthetic clause map may still use the legacy key.
#[derive(Clone, Copy)]
struct ScopeKeys {
    matches: &'static str,
    with_clauses: &'static str,
    linear_clauses: &'static str,
    mutations: &'static str,
    /// Pipeline items hold one match/with/mutation rather than a list, so the
    /// path must not add the synthetic list index.
    single_items: bool,
    pipeline_item: Option<usize>,
}

impl Default for ScopeKeys {
    fn default() -> Self {
        Self {
            matches: "matches",
            with_clauses: "with_clauses",
            linear_clauses: "linear_clauses",
            mutations: "mutations",
            single_items: false,
            pipeline_item: None,
        }
    }
}

impl ScopeKeys {
    fn pipeline(index: usize) -> Self {
        Self {
            matches: "match",
            with_clauses: "with",
            linear_clauses: "linear",
            mutations: "mutation",
            single_items: true,
            pipeline_item: Some(index),
        }
    }
}

/// Checks that every variable reference resolves at the point the consumer
/// emits it.
#[inline(never)]
fn validate_spec_scope_inner(
    spec: &Map<String, Value>,
    path: &SpecPath,
    scope: &mut SpecScope,
    depth: usize,
    keys: &ScopeKeys,
    inherited_last_with: Option<usize>,
) -> Result<(), SpecError> {
    if depth > MAX_AST_DEPTH {
        return Ok(());
    }
    let hints = collect_scope_hints(spec, keys);
    let mut last_with: Option<usize> = inherited_last_with;

    if let Some(load_item) = spec.get("load_csv")
        && !load_item.is_null()
        && let Some(sequence) = load_item.as_array()
        && let Some(alias) = array_string(sequence, 2)
    {
        scope.bind(&alias);
    }

    if let Some(unwinds_item) = spec.get("unwinds")
        && let Some(unwinds) = unwinds_item.as_array()
    {
        for entry in unwinds {
            if let Some((sequence, _)) = seq_tag(entry)
                && let Some(alias) = array_string(sequence, 1)
            {
                scope.bind(&alias);
            }
        }
    }

    if let Some(matches_item) = spec.get(keys.matches)
        && let Some(matches) = matches_item.as_array()
    {
        let matches_path = path.key(keys.matches);
        for (index, entry) in matches.iter().enumerate() {
            let Some(match_dict) = entry.as_object() else {
                continue;
            };
            let match_path = if keys.single_items {
                matches_path.clone()
            } else {
                matches_path.index(index)
            };
            if let Some(paths_item) = match_dict.get("paths")
                && let Some(paths) = paths_item.as_array()
            {
                let paths_path = match_path.key("paths");
                for (path_index, path_item) in paths.iter().enumerate() {
                    let Some(steps) = path_item.as_array() else {
                        continue;
                    };
                    let bound = validate_path_steps_scope(
                        steps,
                        &paths_path.index(path_index),
                        scope,
                        ScopeClause::Match,
                        last_with,
                        &hints,
                        depth,
                    )?;
                    for name in bound {
                        scope.bind(&name);
                    }
                }
            }
            if let Some(path_variable) = map_string(match_dict, "path_variable") {
                scope.bind(&path_variable);
            }
            if let Some(where_item) = match_dict.get("where")
                && !where_item.is_null()
            {
                validate_where_scope(
                    where_item,
                    &match_path.key("where"),
                    scope,
                    ScopeClause::Match,
                    &hints,
                    ScopeGate {
                        last_with,
                        projections: None,
                    },
                    depth,
                )?;
            }
        }
    }

    if let Some(linear_item) = spec.get(keys.linear_clauses)
        && let Some(linear) = linear_item.as_array()
    {
        let linear_path = path.key(keys.linear_clauses);
        for (index, entry) in linear.iter().enumerate() {
            let Some((sequence, tag)) = seq_tag(entry) else {
                continue;
            };
            let entry_path = if keys.single_items {
                linear_path.clone()
            } else {
                linear_path.index(index)
            };
            match tag {
                "let" => {
                    if let Some(expression) = sequence.get(2) {
                        validate_expr_scope(
                            expression,
                            &entry_path.index(2),
                            scope,
                            ScopeClause::LinearLet,
                            last_with,
                            &hints,
                            depth,
                        )?;
                    }
                    if let Some(variable) = array_string(sequence, 1) {
                        if scope.contains(&variable) {
                            return Err(make_spec_err(
                                &entry_path.index(1),
                                format!(
                                    "LET cannot re-bind '{variable}': it is already bound in scope, and the openCypher lowering `WITH *, <expression> AS {variable}` duplicates an output column (Neo4j and FalkorDB silently replace the binding and Memgraph rejects it). Choose a new name"
                                ),
                            ));
                        }
                        scope.bind(&variable);
                    }
                }
                "filter" => {
                    if let Some(predicate) = sequence.get(1) {
                        validate_expr_scope(
                            predicate,
                            &entry_path.index(1),
                            scope,
                            ScopeClause::LinearFilter,
                            last_with,
                            &hints,
                            depth,
                        )?;
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(with_item) = spec.get(keys.with_clauses)
        && let Some(with_clauses) = with_item.as_array()
    {
        let with_path = path.key(keys.with_clauses);
        for (index, entry) in with_clauses.iter().enumerate() {
            let Some(with_dict) = entry.as_object() else {
                continue;
            };
            let entry_path = if keys.single_items {
                with_path.clone()
            } else {
                with_path.index(index)
            };
            // A pipeline validates one WITH item at a time, so diagnostics must
            // name the item's absolute /pipeline/<i> index rather than 0.
            let display_index = if keys.single_items {
                keys.pipeline_item.unwrap_or(index)
            } else {
                index
            };
            let before = scope.clone();
            let projections_item = with_dict.get("projections");
            let only_projected = dict_flag_is_true(with_dict, "distinct")
                || projections_item.is_some_and(projections_contain_aggregation);
            let has_wildcard = projections_item
                .and_then(Value::as_array)
                .is_some_and(|items| items.iter().any(projection_spec_is_wildcard));
            let mut projected = if has_wildcard {
                before.clone()
            } else {
                SpecScope {
                    names: HashSet::new(),
                    valid_identifiers: before.valid_identifiers,
                }
            };
            if let Some(projections) = projections_item
                && let Some(projections) = projections.as_array()
            {
                let projections_path = entry_path.key("projections");
                let wildcard_positions: Vec<usize> = projections
                    .iter()
                    .enumerate()
                    .filter_map(|(position, item)| {
                        projection_spec_is_wildcard(item).then_some(position)
                    })
                    .collect();
                if let Some(position) = wildcard_positions.get(1) {
                    return Err(make_spec_err(
                        &projections_path.index(*position),
                        "a WITH clause may contain at most one wildcard projection: write `[\"wildcard\"]` once and add the computed columns next to it",
                    ));
                }
                if let Some(position) = wildcard_positions.first()
                    && *position != 0
                {
                    return Err(make_spec_err(
                        &projections_path.index(*position),
                        "the wildcard projection ['wildcard'] must be the first item of its WITH clause; move it to the start and add the computed columns after it",
                    ));
                }
                if let Some(position) = wildcard_positions.first()
                    && before.names.is_empty()
                {
                    return Err(make_spec_err(
                        &projections_path.index(*position),
                        "WITH * requires at least one variable in scope; bind a variable with a match, unwind, load_csv or an earlier WITH projection before using `[\"wildcard\"]`",
                    ));
                }
                let mut seen_names = has_wildcard.then(|| before.names.clone());
                for (projection_index, projection) in projections.iter().enumerate() {
                    let projection_path = projections_path.index(projection_index);
                    validate_with_projection_alias(projection, &projection_path)?;
                    let outputs = validate_projection_item_scope(
                        projection,
                        &projection_path,
                        &before,
                        ScopeClause::WithProjection {
                            index: display_index,
                        },
                        last_with,
                        &hints,
                        depth,
                    )?;
                    if let Some(name) = spec_projection_column_name(projection)
                        && let Some(seen) = seen_names.as_mut()
                        && !seen.insert(name.clone())
                    {
                        return Err(make_spec_err(
                            &projection_path,
                            format!(
                                "duplicate output column '{name}' in WITH: the wildcard projects every variable in scope, so an extra item cannot introduce '{name}' again; rename the item's alias or remove it"
                            ),
                        ));
                    }
                    for name in outputs.projected {
                        projected.bind(&name);
                    }
                }
            }
            if let Some(where_item) = with_dict.get("where")
                && !where_item.is_null()
            {
                let mut where_scope = projected.clone();
                if !only_projected {
                    where_scope.include(&before);
                }
                let projections_slice = projections_item.and_then(Value::as_array);
                validate_where_scope(
                    where_item,
                    &entry_path.key("where"),
                    &where_scope,
                    ScopeClause::WithWhere {
                        index: display_index,
                        only_projected,
                    },
                    &hints,
                    ScopeGate {
                        last_with,
                        projections: if only_projected {
                            projections_slice.map(Vec::as_slice)
                        } else {
                            None
                        },
                    },
                    depth,
                )?;
            }
            if let Some(order_item) = with_dict.get("order_by")
                && !order_item.is_null()
                && let Some(order_entries) = order_item.as_array()
            {
                let order_path = entry_path.key("order_by");
                let mut order_scope = projected.clone();
                if !only_projected {
                    order_scope.include(&before);
                }
                for (order_index, order_entry) in order_entries.iter().enumerate() {
                    validate_order_by_scope(
                        order_entry,
                        &order_path.index(order_index),
                        &order_scope,
                        ScopeClause::WithOrderBy {
                            index: display_index,
                            only_projected,
                        },
                        &hints,
                        ScopeGate {
                            last_with,
                            projections: if only_projected {
                                projections_item
                                    .and_then(Value::as_array)
                                    .map(Vec::as_slice)
                            } else {
                                None
                            },
                        },
                        depth,
                    )?;
                }
            }
            *scope = projected;
            last_with = Some(display_index);
        }
    }

    if let Some(mutations_item) = spec.get(keys.mutations)
        && let Some(mutations) = mutations_item.as_array()
    {
        let mutations_path = path.key(keys.mutations);
        for (index, entry) in mutations.iter().enumerate() {
            let Some((sequence, tag)) = seq_tag(entry) else {
                continue;
            };
            let entry_path = if keys.single_items {
                mutations_path.clone()
            } else {
                mutations_path.index(index)
            };
            let clause = ScopeClause::Mutation;
            match tag {
                "create" => {
                    if let Some(paths) = sequence.get(1)
                        && let Some(paths) = paths.as_array()
                    {
                        let paths_path = entry_path.index(1);
                        for (path_index, path_item) in paths.iter().enumerate() {
                            let Some(steps) = path_item.as_array() else {
                                continue;
                            };
                            let bound = validate_path_steps_scope(
                                steps,
                                &paths_path.index(path_index),
                                scope,
                                clause,
                                last_with,
                                &hints,
                                depth,
                            )?;
                            for name in bound {
                                scope.bind(&name);
                            }
                        }
                    }
                }
                "merge" => {
                    if let Some(path_item) = sequence.get(1)
                        && let Some(steps) = path_item.as_array()
                    {
                        let bound = validate_path_steps_scope(
                            steps,
                            &entry_path.index(1),
                            scope,
                            clause,
                            last_with,
                            &hints,
                            depth,
                        )?;
                        for name in bound {
                            scope.bind(&name);
                        }
                    }
                    for list_index in [2, 3] {
                        if let Some(sets) = sequence.get(list_index)
                            && let Some(sets) = sets.as_array()
                        {
                            let sets_path = entry_path.index(list_index);
                            for (set_index, set_item) in sets.iter().enumerate() {
                                let Some((set, _)) = seq_tag(set_item) else {
                                    continue;
                                };
                                let set_path = sets_path.index(set_index);
                                if let Some(variable) = array_string(set, 0) {
                                    ensure_in_scope(
                                        &variable,
                                        &set_path.index(0),
                                        scope,
                                        clause,
                                        last_with,
                                        &hints,
                                    )?;
                                }
                                if let Some(value) = set.get(2) {
                                    validate_expr_scope(
                                        value,
                                        &set_path.index(2),
                                        scope,
                                        clause,
                                        last_with,
                                        &hints,
                                        depth,
                                    )?;
                                }
                            }
                        }
                    }
                }
                "set" => {
                    check_spec_arity_bounded(
                        sequence,
                        &entry_path,
                        "mutation 'set'",
                        3,
                        4,
                        "[set, variable, map] or [set, variable, property, value]",
                    )?;
                    if let Some(variable) = array_string(sequence, 1) {
                        ensure_in_scope(
                            &variable,
                            &entry_path.index(1),
                            scope,
                            clause,
                            last_with,
                            &hints,
                        )?;
                    }
                    let expr_idx = if sequence.len() == 3 { 2 } else { 3 };
                    if let Some(value) = sequence.get(expr_idx) {
                        validate_expr_scope(
                            value,
                            &entry_path.index(expr_idx),
                            scope,
                            clause,
                            last_with,
                            &hints,
                            depth,
                        )?;
                    }
                }
                "delete" => {
                    if let Some(targets) = sequence.get(2)
                        && let Some(targets) = targets.as_array()
                    {
                        let targets_path = entry_path.index(2);
                        for (target_index, target) in targets.iter().enumerate() {
                            if let Some(variable) = target.as_str() {
                                ensure_in_scope(
                                    variable,
                                    &targets_path.index(target_index),
                                    scope,
                                    clause,
                                    last_with,
                                    &hints,
                                )?;
                            }
                        }
                    }
                }
                "remove" => {
                    if let Some(variable) = array_string(sequence, 1) {
                        ensure_in_scope(
                            &variable,
                            &entry_path.index(1),
                            scope,
                            clause,
                            last_with,
                            &hints,
                        )?;
                    }
                }
                _ => {}
            }
        }
    }

    let mut return_names = Vec::new();
    if let Some(projections) = spec.get("projections")
        && let Some(projections) = projections.as_array()
    {
        let projections_path = path.key("projections");
        let wildcard_positions: Vec<usize> = projections
            .iter()
            .enumerate()
            .filter_map(|(position, item)| projection_spec_is_wildcard(item).then_some(position))
            .collect();
        if let Some(position) = wildcard_positions.get(1) {
            return Err(make_spec_err(
                &projections_path.index(*position),
                "a RETURN clause may contain at most one wildcard projection: write `[\"wildcard\"]` once and add the computed columns next to it",
            ));
        }
        if let Some(position) = wildcard_positions.first()
            && *position != 0
        {
            return Err(make_spec_err(
                &projections_path.index(*position),
                "the wildcard projection ['wildcard'] must be the first item of its RETURN clause; move it to the start and add the computed columns after it",
            ));
        }
        if let Some(position) = wildcard_positions.first()
            && scope.names.is_empty()
        {
            return Err(make_spec_err(
                &projections_path.index(*position),
                "RETURN * requires at least one variable in scope; bind a variable with a match, unwind, load_csv or an earlier WITH projection before using `[\"wildcard\"]`",
            ));
        }
        if !wildcard_positions.is_empty() {
            let mut names: Vec<String> = scope.names.iter().cloned().collect();
            names.sort();
            return_names.extend(names);
        }
        let mut seen_names = if wildcard_positions.is_empty() {
            None
        } else {
            Some(return_names.iter().cloned().collect::<HashSet<String>>())
        };
        for (index, projection) in projections.iter().enumerate() {
            let outputs = validate_projection_item_scope(
                projection,
                &projections_path.index(index),
                scope,
                ScopeClause::Return,
                last_with,
                &hints,
                depth,
            )?;
            if let Some(name) = spec_projection_column_name(projection)
                && let Some(seen) = seen_names.as_mut()
                && !seen.insert(name.clone())
            {
                return Err(make_spec_err(
                    &projections_path.index(index),
                    format!(
                        "duplicate output column '{name}' in RETURN: the wildcard expands to every variable in scope, so '{name}' would appear twice; remove the item or rename its alias"
                    ),
                ));
            }
            for name in outputs.projected {
                return_names.push(name);
            }
        }
    }
    if let Some(order_item) = spec.get("order_by")
        && !order_item.is_null()
        && let Some(order_entries) = order_item.as_array()
    {
        let order_path = path.key("order_by");
        let only_projected = dict_flag_is_true(spec, "distinct")
            || spec
                .get("projections")
                .is_some_and(projections_contain_aggregation);
        let mut order_scope = if only_projected {
            SpecScope {
                names: HashSet::new(),
                valid_identifiers: scope.valid_identifiers,
            }
        } else {
            scope.clone()
        };
        for name in return_names {
            order_scope.bind(&name);
        }
        let root_projections = spec.get("projections").and_then(Value::as_array);
        for (index, order_entry) in order_entries.iter().enumerate() {
            validate_order_by_scope(
                order_entry,
                &order_path.index(index),
                &order_scope,
                ScopeClause::RootOrderBy { only_projected },
                &hints,
                ScopeGate {
                    last_with,
                    projections: if only_projected {
                        root_projections.map(Vec::as_slice)
                    } else {
                        None
                    },
                },
                depth,
            )?;
        }
    }

    Ok(())
}

fn validate_spec_scope(
    spec: &Map<String, Value>,
    path: &SpecPath,
    depth: usize,
) -> Result<(), SpecError> {
    validate_spec_scope_with_scope(spec, path, depth, None)
}

fn validate_spec_scope_with_scope(
    spec: &Map<String, Value>,
    path: &SpecPath,
    depth: usize,
    initial_scope: Option<&SpecScope>,
) -> Result<(), SpecError> {
    let mut scope = initial_scope.cloned().unwrap_or_default();
    validate_spec_scope_inner(spec, path, &mut scope, depth, &ScopeKeys::default(), None)
}

fn build_path(
    builder: &mut QueryBuilder,
    spec: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    if let Some(steps) = spec.as_array() {
        let mut nested = QueryBuilder::new();
        build_path_steps_into_builder(&mut nested, steps, depth, path)?;
        let (nested_arena, nested_handle) = nested.build();
        Ok(builder.import_subarena(nested_arena, nested_handle))
    } else if let Some(dict) = spec.as_object()
        && !dict.contains_key("expr")
    {
        // A query object in a pattern-comprehension path position (the Python
        // SDK passes a Query here). An object-wrapped expression still goes
        // through the expression reader.
        let mut nested = QueryBuilder::new();
        build_query_internal(&mut nested, dict, depth, path, false, None)?;
        let (nested_arena, nested_handle) = nested.build();
        Ok(builder.import_subarena(nested_arena, nested_handle))
    } else {
        value_to_node_handle(builder, spec, depth, path)
    }
}

fn build_subquery_scoped(
    builder: &mut QueryBuilder,
    spec: &Value,
    depth: usize,
    path: &SpecPath,
    initial_scope: &SpecScope,
) -> Result<NodeHandle, SpecError> {
    if let Some(dict) = spec.as_object() {
        let mut nested = QueryBuilder::new();
        build_query_internal(&mut nested, dict, depth, path, false, Some(initial_scope))?;
        let (nested_arena, nested_handle) = nested.build();
        Ok(builder.import_subarena(nested_arena, nested_handle))
    } else {
        Err(make_spec_err(
            path,
            "expected a complete query spec object for this subquery",
        ))
    }
}

fn build_subquery(
    builder: &mut QueryBuilder,
    spec: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<NodeHandle, SpecError> {
    if let Some(dict) = spec.as_object() {
        // Build the nested query in its own builder and import it. Doing this
        // directly avoids a closure frame per nesting level, which matters for
        // the documented expression-depth limit.
        let mut nested = QueryBuilder::new();
        build_query_internal(&mut nested, dict, depth, path, false, None)?;
        let (nested_arena, nested_handle) = nested.build();
        Ok(builder.import_subarena(nested_arena, nested_handle))
    } else if let Some(steps) = spec.as_array() {
        let mut nested = QueryBuilder::new();
        nested.r#match();
        build_path_steps_into_builder(&mut nested, steps, depth, path)?;
        let (nested_arena, nested_handle) = nested.build();
        Ok(builder.import_subarena(nested_arena, nested_handle))
    } else {
        value_to_node_handle(builder, spec, depth, path)
    }
}

const ROOT_SPEC_KEYS: &[&str] = &[
    "spec_version",
    "spec_revision",
    "load_csv",
    "unwinds",
    "matches",
    "mutations",
    "with_clauses",
    "projections",
    "distinct",
    "order_by",
    "skip",
    "limit",
    "execution_mode",
    "pipeline",
    "union",
    "union_all",
    "call",
    // Supported by the consumer and exercised by the round-trip suite, but not
    // yet listed in the v1 schema (schema completeness is tracked separately).
    "linear_clauses",
];

const MATCH_SPEC_KEYS: &[&str] = &[
    "spec_version",
    "spec_revision",
    "optional",
    "path_mode",
    "path_variable",
    "paths",
    "where",
];

const PROCEDURE_CALL_SPEC_KEYS: &[&str] = &["name", "arguments", "yield"];

const CALL_SUBQUERY_SPEC_KEYS: &[&str] = &["query", "import", "in_transactions", "batch_size"];

/// Builds one `#/$defs/ProcedureCallSpec` object into the builder.
///
/// `name` is required and must be one or more identifiers joined by single dots,
/// so a document can never inject statement text through the procedure name; the
/// same rule accepts every built-in and vendor procedure the fluent API accepted
/// before. Each `yield` entry is `<identifier>` or `<identifier> AS <identifier>`.
/// Arguments are ordinary expression positions, so they keep the usual parameter
/// binding and depth rules.
fn apply_procedure_call(
    builder: &mut QueryBuilder,
    value: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let Some(dict) = value.as_object() else {
        return Err(make_spec_err(
            path,
            format!(
                "expected a procedure call object, got {}",
                json_type_name(value)
            ),
        ));
    };
    reject_unknown_keys(dict, path, PROCEDURE_CALL_SPEC_KEYS, "procedure call")?;

    let name_path = path.key("name");
    let Some(name_item) = dict.get("name").filter(|item| !item.is_null()) else {
        return Err(make_spec_err(
            &name_path,
            "missing required 'name' in procedure call.",
        ));
    };
    let name = extract_string(name_item, &name_path, "a string procedure name")?;
    if !crate::ident::is_dotted_identifier(&name) {
        return Err(make_spec_err(
            &name_path,
            format!(
                "invalid procedure name {name:?}: a procedure name is one or more identifiers joined by single dots (for example 'db.labels' or 'apoc.coll.sum', using Unicode letters, digits and '_')"
            ),
        ));
    }

    let mut arguments = Vec::new();
    if let Some(arguments_item) = present_value(dict, "arguments") {
        let arguments_path = path.key("arguments");
        let entries = expect_spec_array(
            arguments_item,
            &arguments_path,
            "procedure call 'arguments'",
        )?;
        for (index, entry) in entries.iter().enumerate() {
            arguments.push(value_to_node_handle(
                builder,
                entry,
                depth,
                &arguments_path.index(index),
            )?);
        }
    }
    builder.call_procedure(name, arguments);

    let mut yield_items = Vec::new();
    let mut yield_outputs: Vec<String> = Vec::new();
    if let Some(yield_item) = present_value(dict, "yield") {
        let yield_path = path.key("yield");
        let entries = expect_spec_array(yield_item, &yield_path, "procedure call 'yield'")?;
        for (index, entry) in entries.iter().enumerate() {
            let entry_path = yield_path.index(index);
            let item = extract_string(entry, &entry_path, "a string yield item")?;
            if !crate::emitters::is_yield_item(&item) {
                return Err(make_spec_err(
                    &entry_path,
                    format!(
                        "invalid yield item {item:?}: expected '<identifier>' or '<identifier> AS <identifier>'"
                    ),
                ));
            }
            if let Some(output) = crate::emitters::yield_item_output_name(&item) {
                if yield_outputs.iter().any(|seen| seen == output) {
                    return Err(make_spec_err(
                        &entry_path,
                        format!(
                            "duplicate yield output name `{output}`: each YIELD entry must bind a different name; rename one entry with '<field> AS <alias>'"
                        ),
                    ));
                }
                yield_outputs.push(output.to_string());
            }
            yield_items.push(item);
        }
    }
    builder.yield_items(yield_items);
    Ok(())
}

/// Builds one `{"call_subquery": {...}}` pipeline item.
///
/// `query` is required and must be a complete query spec object. `import`
/// defaults to `[]`, `in_transactions` to `false`, and `batch_size` to null.
/// A batch size is only valid with `in_transactions` and must be positive.
fn apply_call_subquery(
    builder: &mut QueryBuilder,
    value: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let Some(dict) = value.as_object() else {
        return Err(make_spec_err(
            path,
            format!(
                "expected a CALL subquery object, got {}",
                json_type_name(value)
            ),
        ));
    };
    reject_unknown_keys(dict, path, CALL_SUBQUERY_SPEC_KEYS, "CALL subquery")?;

    let query_path = path.key("query");
    let Some(query) = dict.get("query").filter(|item| !item.is_null()) else {
        return Err(make_spec_err(
            &query_path,
            "missing required 'query' in CALL subquery.",
        ));
    };
    if !query.is_object() {
        return Err(make_spec_err(
            &query_path,
            "Invalid CALL subquery 'query': expected a complete query spec object.",
        ));
    }

    let mut import_variables = Vec::new();
    if let Some(import_item) = present_value(dict, "import") {
        let import_path = path.key("import");
        let entries = expect_spec_array(import_item, &import_path, "CALL subquery 'import'")?;
        let mut seen: Vec<String> = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let entry_path = import_path.index(index);
            let name = extract_string(entry, &entry_path, "a string imported variable name")?;
            if !crate::ident::is_plain_identifier(&name) {
                return Err(make_spec_err(
                    &entry_path,
                    format!(
                        "invalid CALL subquery import {name:?}: imported variables must be plain identifiers (a Unicode letter or '_' followed by Unicode letters, digits and '_')"
                    ),
                ));
            }
            if seen.iter().any(|previous| previous == &name) {
                return Err(make_spec_err(
                    &entry_path,
                    format!(
                        "duplicate CALL subquery import `{name}`: each imported variable may appear only once"
                    ),
                ));
            }
            seen.push(name.clone());
            import_variables.push(name);
        }
    }

    let in_transactions = match present_value(dict, "in_transactions") {
        Some(item) => extract_bool(item, &path.key("in_transactions"), "a boolean")?,
        None => false,
    };
    let batch_size = match present_value(dict, "batch_size") {
        Some(item) => {
            let batch_path = path.key("batch_size");
            let size = extract_u64(item, &batch_path, "a positive integer batch size")?;
            if size == 0 {
                return Err(make_spec_err(
                    &batch_path,
                    "IN TRANSACTIONS batch size must be a positive integer.",
                ));
            }
            if size > i64::MAX as u64 {
                return Err(make_spec_err(
                    &batch_path,
                    format!(
                        "IN TRANSACTIONS batch size does not fit in a signed 64-bit integer; use at most {}.",
                        i64::MAX
                    ),
                ));
            }
            if !in_transactions {
                return Err(make_spec_err(
                    &batch_path,
                    "batch_size is only valid when in_transactions is true.",
                ));
            }
            Some(size)
        }
        None => None,
    };

    let mut inner_scope = SpecScope::default();
    for name in &import_variables {
        inner_scope.bind(name);
    }
    // Validate the body against the imported names here so a scope error keeps
    // the nested JSON Pointer instead of surfacing at the document root when
    // the whole AST is compiled.
    if let Some(query_dict) = query.as_object() {
        validate_complete_spec_scope_with_scope(
            query_dict,
            &query_path,
            depth + 1,
            Some(&inner_scope),
        )?;
    }
    let sub = build_subquery_scoped(builder, query, depth + 1, &query_path, &inner_scope)?;
    if in_transactions {
        builder.call_subquery_in_transactions_handle(sub, import_variables, batch_size);
    } else {
        builder.call_subquery_handle(sub, import_variables);
    }
    Ok(())
}

/// Validates the argument expressions of a root procedure call against an empty
/// scope, so a document that reads an unbound name reports `INVALID_SPEC` with
/// the argument's JSON Pointer.
fn validate_root_procedure_call_scope(
    value: &Value,
    path: &SpecPath,
    depth: usize,
) -> Result<(), SpecError> {
    let Some(dict) = value.as_object() else {
        return Ok(());
    };
    let Some(arguments) = dict.get("arguments").and_then(Value::as_array) else {
        return Ok(());
    };
    let scope = SpecScope::default();
    let hints = ScopeHints::default();
    let arguments_path = path.key("arguments");
    for (index, argument) in arguments.iter().enumerate() {
        validate_expr_scope(
            argument,
            &arguments_path.index(index),
            &scope,
            ScopeClause::ProcedureCall,
            None,
            &hints,
            depth,
        )?;
    }
    Ok(())
}

const WITH_SPEC_KEYS: &[&str] = &[
    "spec_version",
    "spec_revision",
    "distinct",
    "projections",
    "where",
    "order_by",
    "skip",
    "limit",
];

/// Rejects any object key that is not in the closed v1 key set for that object.
fn reject_unknown_keys(
    dict: &Map<String, Value>,
    path: &SpecPath,
    allowed: &[&str],
    what: &str,
) -> Result<(), SpecError> {
    for key in dict.keys() {
        if let Some(kind) = non_string_key_kind(key) {
            return Err(make_spec_err(
                path,
                format!("invalid {what}: object keys must be strings, got {kind}"),
            ));
        }
        if !allowed.contains(&key.as_str()) {
            return Err(make_spec_err(
                &path.key(key),
                format!(
                    "unknown {what} key '{key}'. Allowed keys: {}.",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// Parses a pagination position: a non-negative integer literal or a
/// `["param", name]` reference.
fn parse_pagination(
    val: &Value,
    path: &SpecPath,
    field: &str,
) -> Result<PaginationValue, SpecError> {
    if let Value::Array(array) = val {
        check_spec_arity_bounded(
            array,
            path,
            &format!("'{field}' parameter"),
            2,
            2,
            "[param, name]",
        )?;
        let tag = extract_string(&array[0], &path.index(0), "the string tag 'param'")?;
        if tag != "param" {
            return Err(make_spec_err(
                &path.index(0),
                format!(
                    "Invalid '{field}': expected a non-negative integer or [\"param\", name], got the tag '{tag}'."
                ),
            ));
        }
        let name = extract_string(&array[1], &path.index(1), "a string name")?;
        let name = strip_leading_dollar(name);
        if name.is_empty() {
            return Err(make_spec_err(
                &path.index(1),
                format!("Invalid '{field}': the parameter name must be a non-empty string."),
            ));
        }
        check_spec_param_name(&name, &path.index(1))?;
        return Ok(PaginationValue::Parameter(name));
    }
    Ok(PaginationValue::Count(parse_non_negative(
        val, path, field,
    )?))
}

/// Parses a non-negative `skip` / `offset` / `limit` value.
fn parse_non_negative(val: &Value, path: &SpecPath, field: &str) -> Result<u64, SpecError> {
    if val.is_boolean() {
        return Err(make_spec_err(
            path,
            format!(
                "Invalid '{field}': expected a non-negative integer, got {}.",
                json_type_name(val)
            ),
        ));
    }
    let value: i64 = if matches!(val, Value::Number(number) if number.is_f64()) {
        let number = val
            .as_f64()
            .ok_or_else(|| expected_error(val, path, "a non-negative integer"))?;
        if !number.is_finite() || number.fract() != 0.0 {
            let rendered =
                render_json_scalar(val).unwrap_or_else(|| json_type_name(val).to_string());
            return Err(make_spec_err(
                path,
                format!(
                    "Invalid '{field}': expected a non-negative integer, got {rendered} (not an integral number)."
                ),
            ));
        }
        if number < 0.0 || number > i64::MAX as f64 {
            return Err(make_spec_err(
                path,
                format!("Invalid '{field}': expected a non-negative integer, got {number}."),
            ));
        }
        number as i64
    } else {
        match val {
            Value::Number(number) => number
                .as_i64()
                .ok_or_else(|| expected_error(val, path, "a non-negative integer"))?,
            _ => return Err(expected_error(val, path, "a non-negative integer")),
        }
    };
    if value < 0 {
        return Err(make_spec_err(
            path,
            format!("Invalid '{field}': expected a non-negative integer, got {value}."),
        ));
    }
    Ok(value as u64)
}

/// Maps an aggregation function name to the typed [`AggregationFunc`].
fn aggregation_func_from_name(func: &str, path: &SpecPath) -> Result<AggregationFunc, SpecError> {
    match func {
        "count" => Ok(AggregationFunc::Count),
        "count_distinct" => Ok(AggregationFunc::CountDistinct),
        "sum" => Ok(AggregationFunc::Sum),
        "avg" => Ok(AggregationFunc::Avg),
        "min" => Ok(AggregationFunc::Min),
        "max" => Ok(AggregationFunc::Max),
        "collect" => Ok(AggregationFunc::Collect),
        "collect_distinct" => Ok(AggregationFunc::CollectDistinct),
        other => Err(make_spec_err(
            path,
            format!(
                "Unknown aggregation function '{other}'. Expected count, count_distinct, sum, avg, min, max, collect, or collect_distinct."
            ),
        )),
    }
}

/// The two accepted aggregate projection shapes, shared by arity and type errors.
const AGG_PROJECTION_SHAPES: &str =
    "[agg, expression, func, alias] or [agg, variable, property, func, alias]";

/// Builds one projection item (`field`, `agg`, or `expr`).
fn build_projection_item(
    builder: &mut QueryBuilder,
    item: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let array = expect_spec_array(item, path, "projection")?;
    check_spec_arity(array, path, "projection", 1, "[tag, ...]")?;
    let tag_path = path.index(0);
    let tag = extract_string(&array[0], &tag_path, "a string projection tag")?;
    match tag.as_str() {
        "field" => {
            check_spec_arity_bounded(
                array,
                path,
                "projection 'field'",
                4,
                4,
                "[field, variable, property, alias]",
            )?;
            let var = extract_string(&array[1], &path.index(1), "a string variable")?;
            let prop = extract_string(&array[2], &path.index(2), "a string property")?;
            let alias =
                extract_optional_string(&array[3], &path.index(3), "a string or null alias")?;
            builder.field(var, prop, alias);
        }
        "agg" => {
            check_spec_arity_bounded(array, path, "projection 'agg'", 4, 5, AGG_PROJECTION_SHAPES)?;
            if array.len() == 4 {
                let expr_path = path.index(1);
                let func_path = path.index(2);
                let func_str =
                    extract_string(&array[2], &func_path, "a string aggregation function")?;
                let alias =
                    extract_optional_string(&array[3], &path.index(3), "a string or null alias")?;
                let agg = aggregation_func_from_name(&func_str, &func_path)?;
                let expr =
                    value_to_node_handle_in_projection(builder, &array[1], depth, &expr_path)?;
                builder.select_aggregate(expr, agg, alias);
            } else {
                let var_path = path.index(1);
                if !array[1].is_string() {
                    return Err(make_spec_err(
                        &var_path,
                        format!(
                            "Invalid 'projection 'agg'': a 5-item aggregate requires a string variable at index 1, got {}. The two supported shapes are {AGG_PROJECTION_SHAPES}.",
                            json_type_name(&array[1])
                        ),
                    ));
                }
                let var = extract_string(&array[1], &var_path, "a string variable")?;
                let prop = extract_string(&array[2], &path.index(2), "a string property")?;
                let func_path = path.index(3);
                let func_str =
                    extract_string(&array[3], &func_path, "a string aggregation function")?;
                let alias =
                    extract_optional_string(&array[4], &path.index(4), "a string or null alias")?;
                let agg = aggregation_func_from_name(&func_str, &func_path)?;
                if prop == "*" || prop.is_empty() {
                    let expr = builder.ident(var);
                    builder.select_aggregate(expr, agg, alias);
                } else {
                    builder.select_property_aggregate(var, prop, agg, alias);
                }
            }
        }
        "wildcard" => {
            if array.len() != 1 {
                return Err(make_spec_err(
                    path,
                    format!(
                        "Invalid projection 'wildcard': expected exactly ['wildcard'] with no other items, got {} item(s). A wildcard cannot carry an alias, an aggregation, or an expression.",
                        array.len()
                    ),
                ));
            }
            builder.select_wildcard();
        }
        "expr" => {
            check_spec_arity_bounded(
                array,
                path,
                "projection 'expr'",
                3,
                3,
                "[expr, expression, alias]",
            )?;
            let expr_path = path.index(1);
            let expr_spec = &array[1];
            let mut alias =
                extract_optional_string(&array[2], &path.index(2), "a string or null alias")?;
            if alias.is_none() {
                alias = extract_alias_from_expr_spec(expr_spec, &expr_path)?;
            }
            let handle = value_to_node_handle_in_projection(builder, expr_spec, depth, &expr_path)?;
            builder.select_expr(handle, alias);
        }
        other => {
            return Err(make_spec_err(
                &tag_path,
                format!(
                    "Unknown projection tag '{other}'. Expected 'field', 'agg', 'expr', or 'wildcard'."
                ),
            ));
        }
    }
    Ok(())
}

// Ordered pipeline and union clause builders. They live in a submodule so
// rustfmt and clippy cover them, and share the private spec helpers above
// through `use super::*` with only the entry points exposed to this module.
mod pipeline_helpers;

use pipeline_helpers::{
    apply_execution_mode, build_pipeline_or_union, present_value,
    validate_complete_spec_scope_with_scope,
};

/// True when a union branch spec returns a wildcard at any depth: a flat
/// `projections` list, a pipeline `return` item, or a nested union branch.
fn branch_spec_uses_return_wildcard(item: &Value) -> bool {
    let Some(dict) = item.as_object() else {
        return false;
    };
    if dict
        .get("projections")
        .and_then(Value::as_array)
        .is_some_and(|projections| projections.iter().any(projection_spec_is_wildcard))
    {
        return true;
    }
    if let Some(pipeline) = dict.get("pipeline").and_then(Value::as_array)
        && pipeline.iter().any(|entry| {
            entry
                .as_object()
                .and_then(|entry| entry.get("return"))
                .and_then(Value::as_object)
                .and_then(|return_dict| return_dict.get("projections"))
                .and_then(Value::as_array)
                .is_some_and(|projections| projections.iter().any(projection_spec_is_wildcard))
        })
    {
        return true;
    }
    ["union", "union_all"].into_iter().any(|key| {
        dict.get(key)
            .and_then(Value::as_array)
            .is_some_and(|branches| branches.iter().any(branch_spec_uses_return_wildcard))
    })
}

fn build_query_internal(
    builder: &mut QueryBuilder,
    spec: &Map<String, Value>,
    depth: usize,
    path: &SpecPath,
    require_version: bool,
    parent_scope: Option<&SpecScope>,
) -> Result<(), SpecError> {
    // Spec Versioning & Compatibility Check:
    // Requires top-level "spec_version": 1 in accordance with the Query Spec
    // Interchange Protocol v1.
    let version_path = path.key("spec_version");
    match spec.get("spec_version") {
        Some(ver_item) => {
            let ver = extract_u32(ver_item, &version_path, "an integer major version number")?;
            if ver != SPEC_VERSION {
                return Err(make_spec_err(
                    &version_path,
                    format!(
                        "Unsupported query spec_version: {ver}. Supported major versions: {SPEC_VERSION}."
                    ),
                ));
            }
        }
        None => {
            if require_version {
                return Err(make_spec_err(
                    &version_path,
                    format!(
                        "Missing required 'spec_version' in query spec dictionary. Expected 'spec_version': {SPEC_VERSION}."
                    ),
                ));
            }
        }
    }
    validate_spec_revision(spec.get("spec_revision"), path, "The query spec")?;

    if spec.contains_key("offset") {
        return Err(make_spec_err(
            &path.key("offset"),
            "Unknown top-level query spec key 'offset': use \"skip\" instead of \"offset\".",
        ));
    }

    reject_unknown_keys(spec, path, ROOT_SPEC_KEYS, "top-level query spec")?;

    if let Some(call_item) = present_value(spec, "call") {
        const CALL_CONFLICTS: &[&str] = &[
            "pipeline",
            "union",
            "union_all",
            "load_csv",
            "unwinds",
            "matches",
            "mutations",
            "with_clauses",
            "linear_clauses",
            "projections",
            "distinct",
            "order_by",
            "skip",
            "limit",
        ];
        for key in CALL_CONFLICTS {
            if present_value(spec, key).is_some() {
                return Err(make_spec_err(
                    &path.key(key),
                    format!(
                        "'call' cannot be combined with '{key}': a root call is the whole statement. Put the procedure call and the other clauses in an ordered pipeline instead, for example {{\"pipeline\": [{{\"call\": ...}}, {{\"return\": ...}}]}}"
                    ),
                ));
            }
        }
        let call_path = path.key("call");
        apply_procedure_call(builder, call_item, depth, &call_path)?;
        validate_root_procedure_call_scope(call_item, &call_path, depth)?;
        if let Some(mode) = present_value(spec, "execution_mode") {
            apply_execution_mode(builder, mode, &path.key("execution_mode"))?;
        }
        return Ok(());
    }

    if present_value(spec, "pipeline").is_some()
        || present_value(spec, "union").is_some()
        || present_value(spec, "union_all").is_some()
    {
        for key in ["union", "union_all"] {
            let Some(branches) = spec.get(key).and_then(Value::as_array) else {
                continue;
            };
            for (index, branch) in branches.iter().enumerate() {
                if branch_spec_uses_return_wildcard(branch) {
                    return Err(make_spec_err(
                        &path.key(key).index(index),
                        format!(
                            "UNION branch {} cannot use RETURN *: every branch must name the same output columns in the same order, and `*` depends on the variables each branch happens to bind. Project the variables explicitly, for example [\"field\", \"p\", \"name\", \"name\"]",
                            index + 1
                        ),
                    ));
                }
            }
        }
        build_pipeline_or_union(builder, spec, depth, path, parent_scope)?;
        if depth == 0 {
            validate_complete_spec_scope_with_scope(spec, path, depth, parent_scope)?;
        }
        return Ok(());
    }

    // Query Spec documents are unordered JSON maps whose keys represent fixed
    // AST slots; let the spec consumer populate builder slots in key order.
    builder.ignore_clause_order();

    let mut produced_clause = false;
    let mut mutation_count = 0usize;
    let mut with_clause_count = 0usize;
    let mut has_root_projections = false;

    if let Some(load_csv_item) = spec.get("load_csv")
        && !load_csv_item.is_null()
    {
        let item_path = path.key("load_csv");
        let array = expect_spec_array(load_csv_item, &item_path, "load_csv")?;
        check_spec_arity_bounded(
            array,
            &item_path,
            "load_csv",
            3,
            3,
            "[url, with_headers, alias]",
        )?;
        let url = extract_string(&array[0], &item_path.index(0), "a string URL")?;
        let with_headers = extract_bool(&array[1], &item_path.index(1), "a boolean")?;
        let alias = extract_string(&array[2], &item_path.index(2), "a string alias")?;
        builder.load_csv(url, with_headers, alias);
        produced_clause = true;
    }

    if let Some(unwinds_item) = spec.get("unwinds") {
        let key_path = path.key("unwinds");
        let unwinds = expect_spec_array(unwinds_item, &key_path, "unwinds")?;
        for (idx, item) in unwinds.iter().enumerate() {
            let item_path = key_path.index(idx);
            let array = expect_spec_array(item, &item_path, "unwinds entry")?;
            check_spec_arity_bounded(array, &item_path, "unwinds entry", 2, 2, "[param, alias]")?;
            let param_name =
                extract_string(&array[0], &item_path.index(0), "a string parameter name")?;
            let param_name = strip_leading_dollar(param_name);
            if param_name.is_empty() {
                return Err(make_spec_err(
                    &item_path.index(0),
                    "Invalid 'unwinds entry': the parameter name must be a non-empty string.",
                ));
            }
            check_spec_param_name(&param_name, &item_path.index(0))?;
            let alias = extract_string(&array[1], &item_path.index(1), "a string alias")?;
            builder.unwind_param(param_name, alias);
            produced_clause = true;
        }
    }

    if let Some(matches_item) = spec.get("matches") {
        let key_path = path.key("matches");
        let matches = expect_spec_array(matches_item, &key_path, "matches")?;
        for (idx, m) in matches.iter().enumerate() {
            let m_path = key_path.index(idx);
            let Some(m_dict) = m.as_object() else {
                return Err(make_spec_err(
                    &m_path,
                    format!("expected a match clause object, got {}", json_type_name(m)),
                ));
            };
            reject_unknown_keys(m_dict, &m_path, MATCH_SPEC_KEYS, "match clause")?;
            if let Some(m_ver_item) = m_dict.get("spec_version") {
                let version_path = m_path.key("spec_version");
                let m_ver =
                    extract_u32(m_ver_item, &version_path, "an integer major version number")?;
                if m_ver != SPEC_VERSION {
                    return Err(make_spec_err(
                        &version_path,
                        format!(
                            "Unsupported match clause spec_version: {m_ver}. Supported major versions: {SPEC_VERSION}."
                        ),
                    ));
                }
            }
            validate_spec_revision(m_dict.get("spec_revision"), &m_path, "The match clause")?;
            let paths_item = m_dict.get("paths").ok_or_else(|| {
                make_spec_err(
                    &m_path.key("paths"),
                    "missing required 'paths' in match clause.",
                )
            })?;
            if paths_item.is_null() {
                return Err(make_spec_err(
                    &m_path.key("paths"),
                    "missing required 'paths' in match clause.",
                ));
            }
            let paths_path = m_path.key("paths");
            let paths = expect_spec_array(paths_item, &paths_path, "paths")?;

            let is_optional = if let Some(optional_item) = m_dict.get("optional") {
                if optional_item.is_null() {
                    false
                } else {
                    extract_bool(optional_item, &m_path.key("optional"), "a boolean")?
                }
            } else {
                false
            };
            if is_optional {
                builder.optional_match();
            } else {
                builder.r#match();
            }

            if let Some(mode_item) = m_dict.get("path_mode")
                && !mode_item.is_null()
            {
                let mode_path = m_path.key("path_mode");
                let mode_str = extract_string(mode_item, &mode_path, "a string path mode")?;
                let mode = match mode_str.as_str() {
                    "trail" => PathMode::Trail,
                    "simple" => PathMode::Simple,
                    "acyclic" => PathMode::Acyclic,
                    "walk" => PathMode::Walk,
                    "none" => PathMode::None,
                    other => {
                        return Err(make_spec_err(
                            &mode_path,
                            format!(
                                "unknown path_mode '{other}'. Expected 'trail', 'simple', 'acyclic', 'walk', or 'none'."
                            ),
                        ));
                    }
                };
                builder.path_mode(mode);
            }
            if let Some(var_item) = m_dict.get("path_variable")
                && !var_item.is_null()
            {
                let var_path = m_path.key("path_variable");
                let variable = extract_string(var_item, &var_path, "a string path variable")?;
                builder.path_variable(variable);
            }
            if paths.is_empty() {
                return Err(make_spec_err(
                    &paths_path,
                    "a match clause needs at least one path; an empty 'paths' list has no pattern and would leave its predicates unattached",
                ));
            }

            for (p_idx, p_steps) in paths.iter().enumerate() {
                if p_idx > 0 {
                    builder.pattern();
                }
                let p_path = paths_path.index(p_idx);
                let steps = expect_spec_array(p_steps, &p_path, "path")?;
                if !steps.is_empty() {
                    produced_clause = true;
                }
                build_path_steps_into_builder(builder, steps, depth, &p_path)?;
            }

            if let Some(where_item) = m_dict.get("where")
                && !where_item.is_null()
            {
                build_where_predicates(builder, where_item, depth, &m_path.key("where"))?;
            }
        }
    }

    if let Some(mutations_item) = spec.get("mutations") {
        let key_path = path.key("mutations");
        let mutations = expect_spec_array(mutations_item, &key_path, "mutations")?;
        mutation_count = mutations.len();
        for (idx, mut_item) in mutations.iter().enumerate() {
            let mut_path = key_path.index(idx);
            let array = expect_spec_array(mut_item, &mut_path, "mutation")?;
            check_spec_arity(array, &mut_path, "mutation", 1, "[tag, ...]")?;
            let tag_path = mut_path.index(0);
            let tag = extract_string(&array[0], &tag_path, "a string mutation tag")?;
            match tag.as_str() {
                "create" => {
                    check_spec_arity_bounded(
                        array,
                        &mut_path,
                        "mutation 'create'",
                        2,
                        2,
                        "[create, paths]",
                    )?;
                    builder.create();
                    let paths_path = mut_path.index(1);
                    let paths =
                        expect_spec_array(&array[1], &paths_path, "mutation 'create' paths")?;
                    for (p_idx, p_steps) in paths.iter().enumerate() {
                        if p_idx > 0 {
                            builder.pattern();
                        }
                        let p_path = paths_path.index(p_idx);
                        let steps = expect_spec_array(p_steps, &p_path, "mutation 'create' path")?;
                        build_path_steps_into_builder(builder, steps, depth, &p_path)?;
                    }
                }
                "merge" => {
                    check_spec_arity_bounded(
                        array,
                        &mut_path,
                        "mutation 'merge'",
                        4,
                        4,
                        "[merge, path, on_create_set, on_match_set]",
                    )?;
                    builder.merge();
                    let path_path = mut_path.index(1);
                    let path_steps =
                        expect_spec_array(&array[1], &path_path, "mutation 'merge' path")?;
                    build_path_steps_into_builder(builder, path_steps, depth, &path_path)?;

                    let on_create_path = mut_path.index(2);
                    let on_creates = expect_spec_array(
                        &array[2],
                        &on_create_path,
                        "merge 'on_create_set' entries",
                    )?;
                    for (s_idx, item) in on_creates.iter().enumerate() {
                        let item_path = on_create_path.index(s_idx);
                        let set_array =
                            expect_spec_array(item, &item_path, "merge 'on_create_set' entry")?;
                        check_spec_arity_bounded(
                            set_array,
                            &item_path,
                            "merge 'on_create_set' entry",
                            3,
                            3,
                            "[variable, property, value]",
                        )?;
                        let var = extract_string(
                            &set_array[0],
                            &item_path.index(0),
                            "a string variable",
                        )?;
                        let prop = extract_string(
                            &set_array[1],
                            &item_path.index(1),
                            "a string property",
                        )?;
                        let value = value_to_node_handle(
                            builder,
                            &set_array[2],
                            depth,
                            &item_path.index(2),
                        )?;
                        builder.on_create_set_expr(var, prop, value);
                    }

                    let on_match_path = mut_path.index(3);
                    let on_matches = expect_spec_array(
                        &array[3],
                        &on_match_path,
                        "merge 'on_match_set' entries",
                    )?;
                    for (s_idx, item) in on_matches.iter().enumerate() {
                        let item_path = on_match_path.index(s_idx);
                        let set_array =
                            expect_spec_array(item, &item_path, "merge 'on_match_set' entry")?;
                        check_spec_arity_bounded(
                            set_array,
                            &item_path,
                            "merge 'on_match_set' entry",
                            3,
                            3,
                            "[variable, property, value]",
                        )?;
                        let var = extract_string(
                            &set_array[0],
                            &item_path.index(0),
                            "a string variable",
                        )?;
                        let prop = extract_string(
                            &set_array[1],
                            &item_path.index(1),
                            "a string property",
                        )?;
                        let value = value_to_node_handle(
                            builder,
                            &set_array[2],
                            depth,
                            &item_path.index(2),
                        )?;
                        builder.on_match_set_expr(var, prop, value);
                    }
                }
                "set" => {
                    check_spec_arity_bounded(
                        array,
                        &mut_path,
                        "mutation 'set'",
                        3,
                        4,
                        "[set, variable, map] or [set, variable, property, value]",
                    )?;
                    let var = extract_string(&array[1], &mut_path.index(1), "a string variable")?;
                    if array.len() == 3 {
                        let value =
                            value_to_node_handle(builder, &array[2], depth, &mut_path.index(2))?;
                        builder.set_merge_expr(var, value);
                    } else {
                        let prop =
                            extract_string(&array[2], &mut_path.index(2), "a string property")?;
                        let value =
                            value_to_node_handle(builder, &array[3], depth, &mut_path.index(3))?;
                        builder.set_property_expr(var, prop, value);
                    }
                }
                "delete" => {
                    check_spec_arity_bounded(
                        array,
                        &mut_path,
                        "mutation 'delete'",
                        3,
                        3,
                        "[delete, detach, targets]",
                    )?;
                    let detach = extract_bool(&array[1], &mut_path.index(1), "a boolean")?;
                    let targets = extract_string_array(
                        &array[2],
                        &mut_path.index(2),
                        "an array of string variables",
                    )?;
                    if detach {
                        builder.detach_delete(targets);
                    } else {
                        builder.delete(targets);
                    }
                }
                "remove" => {
                    check_spec_arity_bounded(
                        array,
                        &mut_path,
                        "mutation 'remove'",
                        3,
                        3,
                        "[remove, variable, property]",
                    )?;
                    let var = extract_string(&array[1], &mut_path.index(1), "a string variable")?;
                    let prop = extract_string(&array[2], &mut_path.index(2), "a string property")?;
                    builder.remove_property(var, prop);
                }
                other => {
                    return Err(make_spec_err(
                        &tag_path,
                        format!(
                            "Unknown mutation tag: '{other}'. Expected 'create', 'merge', 'set', 'delete', or 'remove'."
                        ),
                    ));
                }
            }
            produced_clause = true;
        }
    }

    if let Some(with_item) = spec.get("with_clauses") {
        let key_path = path.key("with_clauses");
        let with_sequence = expect_spec_array(with_item, &key_path, "with_clauses")?;
        with_clause_count = with_sequence.len();
        for (idx, item) in with_sequence.iter().enumerate() {
            let item_path = key_path.index(idx);
            let Some(with_dict) = item.as_object() else {
                return Err(make_spec_err(
                    &item_path,
                    format!(
                        "expected a with clause object, got {}",
                        json_type_name(item)
                    ),
                ));
            };
            reject_unknown_keys(with_dict, &item_path, WITH_SPEC_KEYS, "with clause")?;
            if let Some(w_ver_item) = with_dict.get("spec_version") {
                let version_path = item_path.key("spec_version");
                let w_ver =
                    extract_u32(w_ver_item, &version_path, "an integer major version number")?;
                if w_ver != SPEC_VERSION {
                    return Err(make_spec_err(
                        &version_path,
                        format!(
                            "Unsupported with clause spec_version: {w_ver}. Supported major versions: {SPEC_VERSION}."
                        ),
                    ));
                }
            }
            validate_spec_revision(
                with_dict.get("spec_revision"),
                &item_path,
                "The with clause",
            )?;
            let proj_item = with_dict.get("projections").ok_or_else(|| {
                make_spec_err(
                    &item_path.key("projections"),
                    "missing required 'projections' in with clause.",
                )
            })?;
            if proj_item.is_null() {
                return Err(make_spec_err(
                    &item_path.key("projections"),
                    "missing required 'projections' in with clause.",
                ));
            }
            let proj_path = item_path.key("projections");
            let projections =
                expect_spec_array(proj_item, &proj_path, "with_clauses 'projections'")?;
            if projections.is_empty() {
                return Err(make_spec_err(
                    &proj_path,
                    "a with clause needs at least one projection; an empty projection list would drop its where, order_by, skip and limit",
                ));
            }
            builder.r#with();
            produced_clause = true;
            if let Some(distinct_item) = with_dict.get("distinct")
                && !distinct_item.is_null()
            {
                let distinct =
                    extract_bool(distinct_item, &item_path.key("distinct"), "a boolean")?;
                if distinct {
                    builder.distinct(true);
                }
            }
            for (p_idx, p) in projections.iter().enumerate() {
                build_projection_item(builder, p, depth, &proj_path.index(p_idx))?;
            }
            if let Some(where_item) = with_dict.get("where")
                && !where_item.is_null()
            {
                build_where_predicates(builder, where_item, depth, &item_path.key("where"))?;
            }
            if let Some(order_item) = with_dict.get("order_by")
                && !order_item.is_null()
            {
                let order_path = item_path.key("order_by");
                let order_entries =
                    expect_spec_array(order_item, &order_path, "with_clauses 'order_by'")?;
                for (o_idx, order_entry) in order_entries.iter().enumerate() {
                    build_order_by_entry(
                        builder,
                        order_entry,
                        depth,
                        &order_path.index(o_idx),
                        "with_clauses 'order_by' entry",
                    )?;
                }
            }
            if let Some(skip_item) = with_dict.get("skip")
                && !skip_item.is_null()
            {
                match parse_pagination(skip_item, &item_path.key("skip"), "skip")? {
                    PaginationValue::Count(skip) => {
                        builder.skip(skip);
                    }
                    PaginationValue::Parameter(name) => {
                        builder.skip_param(name);
                    }
                }
            }
            if let Some(limit_item) = with_dict.get("limit")
                && !limit_item.is_null()
            {
                match parse_pagination(limit_item, &item_path.key("limit"), "limit")? {
                    PaginationValue::Count(limit) => {
                        builder.limit(limit);
                    }
                    PaginationValue::Parameter(name) => {
                        builder.limit_param(name);
                    }
                }
            }
        }
    }

    if let Some(proj_item) = spec.get("projections")
        && !proj_item.is_null()
    {
        let proj_path = path.key("projections");
        let projections = expect_spec_array(proj_item, &proj_path, "projections")?;
        if !projections.is_empty() {
            builder.r#return();
            produced_clause = true;
            has_root_projections = true;
        }
        for (idx, item) in projections.iter().enumerate() {
            build_projection_item(builder, item, depth, &proj_path.index(idx))?;
        }
    }

    // Root pagination and DISTINCT belong to the final RETURN. Without one they
    // would either be dropped or fold into the last pending WITH, silently
    // changing the query's meaning, so reject them at the first offending key.
    if !has_root_projections {
        for key in ["distinct", "order_by", "skip", "limit"] {
            if let Some(item) = spec.get(key)
                && !item.is_null()
            {
                return Err(make_spec_err(
                    &path.key(key),
                    format!(
                        "root-level '{key}' requires 'projections'; add a non-empty root projection list (a RETURN clause) or move it into a with clause"
                    ),
                ));
            }
        }
        // A statement that ends in WITH is not a complete query. Mutations emit
        // after WITH, so a mutation-only tail is fine.
        if with_clause_count > 0 && mutation_count == 0 {
            return Err(make_spec_err(
                &path.key("projections"),
                "a query ending in WITH needs root projections; add a non-empty root 'projections' list to close the statement with RETURN",
            ));
        }
    }

    if let Some(distinct_item) = spec.get("distinct")
        && !distinct_item.is_null()
    {
        let distinct = extract_bool(distinct_item, &path.key("distinct"), "a boolean")?;
        if distinct {
            builder.distinct(true);
        }
    }

    if let Some(order_item) = spec.get("order_by")
        && !order_item.is_null()
    {
        let order_path = path.key("order_by");
        let order_entries = expect_spec_array(order_item, &order_path, "order_by")?;
        for (idx, order_entry) in order_entries.iter().enumerate() {
            build_order_by_entry(
                builder,
                order_entry,
                depth,
                &order_path.index(idx),
                "order_by entry",
            )?;
        }
    }

    if let Some(skip_item) = spec.get("skip")
        && !skip_item.is_null()
    {
        match parse_pagination(skip_item, &path.key("skip"), "skip")? {
            PaginationValue::Count(skip) => {
                builder.skip(skip);
            }
            PaginationValue::Parameter(name) => {
                builder.skip_param(name);
            }
        }
    }

    if let Some(limit_item) = spec.get("limit")
        && !limit_item.is_null()
    {
        match parse_pagination(limit_item, &path.key("limit"), "limit")? {
            PaginationValue::Count(limit) => {
                builder.limit(limit);
            }
            PaginationValue::Parameter(name) => {
                builder.limit_param(name);
            }
        }
    }

    if let Some(linear_item) = spec.get("linear_clauses") {
        let key_path = path.key("linear_clauses");
        let linear = expect_spec_array(linear_item, &key_path, "linear_clauses")?;
        for (idx, item) in linear.iter().enumerate() {
            let item_path = key_path.index(idx);
            let array = expect_spec_array(item, &item_path, "linear_clauses entry")?;
            check_spec_arity(array, &item_path, "linear_clauses entry", 1, "[tag, ...]")?;
            let tag_path = item_path.index(0);
            let tag = extract_string(&array[0], &tag_path, "a string linear clause tag")?;
            match tag.as_str() {
                "let" => {
                    check_spec_arity_bounded(
                        array,
                        &item_path,
                        "linear clause 'let'",
                        3,
                        3,
                        "[let, variable, expression]",
                    )?;
                    let var = extract_string(&array[1], &item_path.index(1), "a string variable")?;
                    let expr =
                        value_to_node_handle(builder, &array[2], depth, &item_path.index(2))?;
                    builder.let_(var, expr);
                }
                "filter" => {
                    check_spec_arity_bounded(
                        array,
                        &item_path,
                        "linear clause 'filter'",
                        2,
                        2,
                        "[filter, predicate]",
                    )?;
                    let predicate =
                        value_to_node_handle(builder, &array[1], depth, &item_path.index(1))?;
                    builder.filter_(predicate);
                }
                other => {
                    return Err(make_spec_err(
                        &tag_path,
                        format!(
                            "Unknown linear clause tag: '{other}'. Expected 'let' or 'filter'."
                        ),
                    ));
                }
            }
            produced_clause = true;
        }
    }

    if let Some(mode_item) = spec.get("execution_mode")
        && !mode_item.is_null()
    {
        let mode_path = path.key("execution_mode");
        let mode_str = extract_string(mode_item, &mode_path, "a string execution mode")?;
        match mode_str.as_str() {
            "normal" => {}
            "explain" => {
                builder.explain();
            }
            "profile" => {
                builder.profile();
            }
            "explain_and_profile" => {
                builder.explain();
                builder.profile();
            }
            other => {
                return Err(make_spec_err(
                    &mode_path,
                    format!(
                        "unknown execution_mode '{other}'. Expected 'normal', 'explain', 'profile', or 'explain_and_profile'."
                    ),
                ));
            }
        }
    }

    if !produced_clause {
        return Err(make_spec_err(
            path,
            "empty query spec: expected at least one of 'call', 'load_csv', 'unwinds', 'matches', 'mutations', 'with_clauses', 'projections', or 'linear_clauses'.",
        ));
    }

    // Scope is checked once for the document root. Nested `exists`/`count`
    // specs are reached from the expression walker with the enclosing scope,
    // so re-checking them from their own build entry point would lose the
    // correlated variables they are allowed to read.
    if depth == 0 {
        validate_spec_scope(spec, path, depth)?;
    }

    Ok(())
}

/// Rejects excessive expression nesting before the recursive builder runs.
///
/// The depth counter mirrors the recursive consumer: every tagged expression
/// array and every object-wrapped expression adds one level, while structural
/// arrays (path steps, spec containers) do not. This keeps the documented
/// depth guard from overflowing the caller's stack on an absurdly deep
/// document. A cheap pass runs first; only an over-limit document pays for the
/// second pass that reconstructs the offending JSON Pointer.
fn check_expression_depth(spec: &Value) -> Result<(), SpecError> {
    if !expression_depth_exceeds(spec) {
        return Ok(());
    }
    let path = first_expression_depth_violation(spec).unwrap_or_else(SpecPath::root);
    Err(make_spec_err(
        &path,
        format!(
            "Maximum AST expression recursion depth exceeded ({MAX_AST_DEPTH}). Query is too deeply nested.",
        ),
    ))
}

fn expression_depth_exceeds(spec: &Value) -> bool {
    let limit = MAX_AST_DEPTH + 1;
    let mut stack = vec![(spec, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        match value {
            Value::Array(items) => {
                let expression = items
                    .first()
                    .and_then(Value::as_str)
                    .is_some_and(is_known_expr_tag);
                let child_depth = if expression { depth + 1 } else { depth };
                if child_depth > limit {
                    return true;
                }
                for item in items {
                    stack.push((item, child_depth));
                }
            }
            Value::Object(members) => {
                let child_depth = if let Some(inner) = members.get("expr") {
                    let child_depth = depth + 1;
                    if child_depth > limit {
                        return true;
                    }
                    stack.push((inner, child_depth));
                    child_depth
                } else {
                    depth
                };
                for (key, value) in members {
                    if key != "expr" {
                        stack.push((value, child_depth));
                    }
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    false
}

fn first_expression_depth_violation(spec: &Value) -> Option<SpecPath> {
    let limit = MAX_AST_DEPTH + 1;
    let mut stack = vec![(spec, 0usize, SpecPath::root())];
    while let Some((value, depth, path)) = stack.pop() {
        match value {
            Value::Array(items) => {
                let expression = items
                    .first()
                    .and_then(Value::as_str)
                    .is_some_and(is_known_expr_tag);
                let child_depth = if expression { depth + 1 } else { depth };
                if child_depth > limit {
                    return Some(path);
                }
                for (index, item) in items.iter().enumerate() {
                    stack.push((item, child_depth, path.index(index)));
                }
            }
            Value::Object(members) => {
                let child_depth = if let Some(inner) = members.get("expr") {
                    let child_depth = depth + 1;
                    if child_depth > limit {
                        return Some(path);
                    }
                    stack.push((inner, child_depth, path.key("expr")));
                    child_depth
                } else {
                    depth
                };
                for (key, value) in members {
                    if key != "expr" {
                        stack.push((value, child_depth, path.key(key)));
                    }
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    None
}

/// Builds a [`QueryBuilder`] from a Query Spec v1 JSON document.
///
/// The top-level value must be an object with `spec_version: 1`. The returned
/// builder has not been validated by an emitter yet; call
/// [`QueryBuilder::try_build`] to finish the AST. Structural failures return a
/// [`SpecError`] with code [`ErrorCode::InvalidSpec`], the JSON Pointer to the
/// offending element and the same message the Python bindings expose.
///
/// # Example
///
/// ```
/// use serde_json::json;
///
/// let spec = json!({
///     "spec_version": 1,
///     "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
///     "projections": [["field", "p", "name", null]]
/// });
/// let builder = voyager_ogm::spec::build_query(&spec).unwrap();
/// assert!(builder.try_build().is_ok());
/// ```
pub fn build_query(spec: &Value) -> Result<QueryBuilder, SpecError> {
    let Some(dict) = spec.as_object() else {
        return Err(make_spec_err(
            &SpecPath::root(),
            format!(
                "expected a query spec object (dict), got {}",
                json_type_name(spec)
            ),
        ));
    };
    check_expression_depth(spec)?;
    let mut builder = QueryBuilder::new();
    build_query_internal(&mut builder, dict, 0, &SpecPath::root(), true, None)?;
    Ok(builder)
}

/// Builds a Query Spec document that is nested inside a fluent expression.
///
/// Nested specs may omit `spec_version`, matching the historical fluent-API
/// behaviour for a dictionary passed in an expression position. The Python
/// bindings use this for such a dictionary; top-level documents should call
/// [`build_query`] instead, which requires `spec_version: 1`.
pub fn build_nested_query(spec: &Value) -> Result<QueryBuilder, SpecError> {
    let Some(dict) = spec.as_object() else {
        return Err(make_spec_err(
            &SpecPath::root(),
            format!(
                "expected a query spec object (dict), got {}",
                json_type_name(spec)
            ),
        ));
    };
    check_expression_depth(spec)?;
    let mut builder = QueryBuilder::new();
    build_query_internal(&mut builder, dict, 0, &SpecPath::root(), false, None)?;
    Ok(builder)
}

fn sanitize_compile_message(message: &str) -> String {
    fn node_kind(text: &str) -> Option<&str> {
        let mut end = 0;
        for (idx, ch) in text.char_indices() {
            let allowed = if idx == 0 {
                ch.is_ascii_uppercase()
            } else {
                ch.is_ascii_alphanumeric() || ch == '_'
            };
            if allowed {
                end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if end == 0 {
            return None;
        }
        let rest = &text[end..];
        if rest.starts_with('(') || rest.starts_with('{') || rest.starts_with(" {") {
            Some(&text[..end])
        } else {
            None
        }
    }
    for marker in [": ", " got "] {
        for (idx, _) in message.match_indices(marker) {
            let tail = &message[idx + marker.len()..];
            if let Some(kind) = node_kind(tail) {
                return format!("{}{kind} (AST node kind)", &message[..idx + marker.len()]);
            }
        }
    }
    message.to_string()
}

fn map_compile_error(error: crate::error::Error) -> SpecError {
    let code = error.code();
    let message = match code {
        // Unsupported-feature, unsupported-dialect, and invalid-input explanations
        // are user-facing guidance, not AST debug dumps, so never truncate them.
        ErrorCode::UnsupportedFeature | ErrorCode::UnsupportedDialect | ErrorCode::InvalidInput => {
            error.to_string()
        }
        _ => sanitize_compile_message(&error.to_string()),
    };
    match code {
        ErrorCode::UnsupportedFeature | ErrorCode::UnsupportedDialect | ErrorCode::InvalidInput => {
            SpecError::new(error.code(), Some(String::new()), message)
        }
        _ => make_spec_err(&SpecPath::root(), message),
    }
}

/// Compiles a Query Spec v1 JSON document for a dialect.
///
/// `dialect` accepts the consumer aliases: `cypher`, `opencypher`, `neo4j`,
/// `memgraph`, `cypher_25`, `falkordb`, `falkor`, `sql_pgq`, `pgq`,
/// `duckpgq`, `sql`, `iso_gql`, `gql`, `age`, `apache_age`, and
/// `postgres_age`. The returned
/// [`SpecCompileResult`] carries the compiled statement and any non-fatal
/// warning the caller should surface.
///
/// Structural failures carry [`ErrorCode::InvalidSpec`] and a JSON Pointer.
/// An unknown dialect carries [`ErrorCode::UnsupportedDialect`] without a
/// path. Emitter limitations keep their [`ErrorCode::UnsupportedFeature`] or
/// [`ErrorCode::UnsupportedDialect`] code.
///
/// # Example
///
/// ```
/// use serde_json::json;
///
/// let spec = json!({
///     "spec_version": 1,
///     "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
///     "projections": [["field", "p", "name", null]]
/// });
/// let result = voyager_ogm::spec::compile(
///     &spec,
///     "cypher",
///     &voyager_ogm::spec::SpecCompileOptions::default(),
/// )
/// .unwrap();
/// assert_eq!(result.compiled.statement, "MATCH (p:Person) RETURN p.name");
/// ```
pub fn compile(
    spec: &Value,
    dialect: &str,
    options: &SpecCompileOptions,
) -> Result<SpecCompileResult, SpecError> {
    let parsed_dialect: Dialect = dialect.parse().map_err(|error: crate::error::Error| {
        SpecError::new(error.code(), None, error.to_string())
    })?;

    let optimization_level = if options.optimize {
        OptimizationLevel::from_str_opt(&options.optimization_level)
    } else {
        OptimizationLevel::None
    };

    let cache_key = if options.use_cache {
        Some(format!(
            "{}:{}:{}:{:?}:{}:{}",
            parsed_dialect.canonical_name(),
            options.graph_name.as_deref().unwrap_or(""),
            serde_json::to_string(spec).unwrap_or_default(),
            optimization_level,
            options
                .engine
                .map(|engine| engine.as_str())
                .unwrap_or_default(),
            options.engine_version.as_deref().unwrap_or("")
        ))
    } else {
        None
    };

    if let Some(key) = &cache_key
        && let Some(cached) = global_query_cache().get(key)
    {
        let warnings = cached.warnings.clone();
        return Ok(SpecCompileResult {
            compiled: cached,
            warnings,
        });
    }

    let builder = build_query(spec)?;
    let compile_options = CompileOptions {
        graph_name: options.graph_name.clone(),
        optimization_level,
        engine: options.engine,
        engine_version: options.engine_version.clone(),
        ..CompileOptions::default()
    };

    let compiled = compile_with_warnings(builder, &parsed_dialect, &compile_options)
        .map_err(|failure| map_compile_error(failure.error).with_warnings(failure.warnings))?;
    let warnings = compiled.warnings.clone();

    if let Some(key) = cache_key {
        global_query_cache().put(key, compiled.clone());
    }

    Ok(SpecCompileResult { compiled, warnings })
}

/// Compiles a Query Spec document and returns both the compiled query and the applied optimization passes.
///
/// This path bypasses the global compiled-query cache because a cached entry does not
/// carry an optimization report.
pub fn compile_with_report(
    spec: &Value,
    dialect: &str,
    options: &SpecCompileOptions,
) -> Result<(SpecCompileResult, crate::optimizer::OptimizationReport), SpecError> {
    let parsed_dialect: Dialect = dialect.parse().map_err(|error: crate::error::Error| {
        SpecError::new(error.code(), None, error.to_string())
    })?;

    let optimization_level = if options.optimize {
        OptimizationLevel::from_str_opt(&options.optimization_level)
    } else {
        OptimizationLevel::None
    };

    let builder = build_query(spec)?;
    let compile_options = CompileOptions {
        graph_name: options.graph_name.clone(),
        optimization_level,
        collect_optimization_report: true,
        engine: options.engine,
        engine_version: options.engine_version.clone(),
        ..CompileOptions::default()
    };

    let (compiled, report) = crate::compile::compile_with_warnings_and_report(
        builder,
        &parsed_dialect,
        &compile_options,
    )
    .map_err(|failure| map_compile_error(failure.error).with_warnings(failure.warnings))?;
    let warnings = compiled.warnings.clone();

    Ok((SpecCompileResult { compiled, warnings }, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn compile_cypher(spec: &Value) -> Result<SpecCompileResult, SpecError> {
        compile(
            spec,
            "cypher",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
    }

    fn base_spec() -> Value {
        json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["field", "p", "name", "n"]]
        })
    }

    #[test]
    fn label_predicate_compiles_in_where() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[["node", "i", ["Node"]]]],
                "where": ["label", "i", ["TextNode"]]
            }],
            "projections": [["field", "i", "name", null]]
        });

        let cypher = compile_cypher(&spec).unwrap();
        assert_eq!(
            cypher.compiled.statement,
            "MATCH (i:Node) WHERE i:TextNode RETURN i.name"
        );

        let age = compile(
            &spec,
            "age",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
        .unwrap();
        assert!(
            age.compiled
                .statement
                .contains("WHERE label(i) = 'TextNode' RETURN i.name")
        );

        let gql = compile(
            &spec,
            "iso_gql",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            gql.compiled.statement,
            "MATCH (i:Node) WHERE i IS TextNode RETURN i.name"
        );

        let pgq_error = compile(
            &spec,
            "sql_pgq",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
        .unwrap_err();
        assert_eq!(pgq_error.code(), ErrorCode::UnsupportedFeature);
    }

    #[test]
    fn label_predicate_multiple_labels_mean_all_of_them() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[["node", "i", ["Node"]]]],
                "where": ["label", "i", ["A", "B"]]
            }],
            "projections": [["field", "i", "name", null]]
        });
        let cypher = compile_cypher(&spec).unwrap();
        assert_eq!(
            cypher.compiled.statement,
            "MATCH (i:Node) WHERE i:A:B RETURN i.name"
        );

        let age = compile(
            &spec,
            "age",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
        .unwrap();
        assert!(
            age.compiled
                .statement
                .contains("WHERE label(i) = 'A' AND label(i) = 'B'")
        );

        let gql = compile(
            &spec,
            "iso_gql",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            gql.compiled.statement,
            "MATCH (i:Node) WHERE i IS A&B RETURN i.name"
        );
    }

    #[test]
    fn label_predicate_rejects_malformed_labels() {
        let cases = [
            (json!(["label", "i", []]), "/matches/0/where/2"),
            (json!(["label", "i", [""]]), "/matches/0/where/2/0"),
            (json!(["label", "i", ["A", 1]]), "/matches/0/where/2/1"),
            (json!(["label", "i", "TextNode"]), "/matches/0/where/2"),
            (json!(["label", "i"]), "/matches/0/where"),
            (json!(["label", "", ["TextNode"]]), "/matches/0/where/1"),
        ];
        for (where_expression, expected_path) in cases {
            let spec = json!({
                "spec_version": 1,
                "matches": [{
                    "paths": [[["node", "i", ["Node"]]]],
                    "where": where_expression
                }],
                "projections": [["field", "i", "name", null]]
            });
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec);
            assert_eq!(error.path(), Some(expected_path));
        }
    }

    #[test]
    fn label_predicate_requires_a_bound_variable() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[["node", "i", ["Node"]]]],
                "where": ["label", "unknown", ["TextNode"]]
            }],
            "projections": [["field", "i", "name", null]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/matches/0/where/1"));
        assert!(
            error
                .message()
                .contains("variable 'unknown' is not in scope")
        );
    }

    #[test]
    fn label_predicate_round_trips_through_spec_export() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[["node", "i", ["Node"]]]],
                "where": ["label", "i", ["A", "B"]]
            }],
            "projections": [["field", "i", "name", null]]
        });
        let builder = build_query(&spec).unwrap();
        let (arena, root) = builder.try_build().unwrap();
        let exported = crate::spec::export::spec_from_ast(&arena, root).unwrap();
        let exported_json = exported.to_json_value();
        assert_eq!(
            exported_json["matches"][0]["where"],
            json!(["label", "i", ["A", "B"]])
        );
    }

    #[test]
    fn spec_export_round_trips_a_non_canonical_pipeline_order() {
        let mut builder = crate::builder::QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#with()
            .field("p", "", None::<&str>)
            .r#match()
            .node(Some("q"), vec!["Person"])
            .r#return()
            .field("q", "name", None::<&str>);
        let (arena, root) = builder.try_build().expect("valid multi-stage pipeline");
        let exported = crate::spec::export::spec_from_ast(&arena, root).unwrap();
        let document = exported.to_json_value();
        assert!(document["pipeline"].is_array(), "{document}");
        let rebuilt = build_query(&document).expect("exported pipeline builds");
        let (rebuilt_arena, rebuilt_root) = rebuilt.try_build().expect("pipeline builds an AST");
        let re_exported = crate::spec::export::spec_from_ast(&rebuilt_arena, rebuilt_root).unwrap();
        let left =
            crate::spec::compile(&document, "cypher", &SpecCompileOptions::default()).unwrap();
        let right = crate::spec::compile(
            &re_exported.to_json_value(),
            "cypher",
            &SpecCompileOptions::default(),
        )
        .unwrap();
        assert_eq!(left.compiled.statement, right.compiled.statement);
    }

    #[test]
    fn spec_export_keeps_a_canonical_single_stage_pipeline() {
        let mut builder = crate::builder::QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#with()
            .field("p", "", None::<&str>)
            .set_property("p", "age", 1i64)
            .r#return()
            .field("p", "name", None::<&str>);
        let (arena, root) = builder.try_build().expect("valid WITH then SET");
        let exported = crate::spec::export::spec_from_ast(&arena, root).unwrap();
        let exported_json = exported.to_json_value();
        assert!(exported_json["with_clauses"].is_array());
        assert!(exported_json["mutations"].is_array());
        // A bare-variable WITH exports the canonical ident form and the
        // re-import still sees `p` after the WITH.
        assert_eq!(
            exported_json["with_clauses"][0]["projections"][0],
            json!(["expr", ["ident", "p"], null])
        );
        let direct = crate::spec::compile(&exported_json, "cypher", &SpecCompileOptions::default())
            .expect("exported WITH p re-imports");
        assert_eq!(
            direct.compiled.statement,
            "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
        );
    }

    #[test]
    fn spec_export_round_trips_a_bare_variable_pipeline() {
        let mut builder = crate::builder::QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#with()
            .field("p", "", None::<&str>)
            .r#match()
            .node(Some("q"), vec!["Person"])
            .r#return()
            .field("p", "name", None::<&str>)
            .field("q", "name", None::<&str>);
        let (arena, root) = builder.try_build().expect("valid WITH p pipeline");
        let exported = crate::spec::export::spec_from_ast(&arena, root).unwrap();
        let document = exported.to_json_value();
        assert!(document["pipeline"].is_array(), "{document}");
        assert_eq!(
            document["pipeline"][1]["with"]["projections"][0],
            json!(["expr", ["ident", "p"], null])
        );
        let rebuilt = crate::spec::compile(&document, "cypher", &SpecCompileOptions::default())
            .expect("exported pipeline re-imports");
        assert_eq!(
            rebuilt.compiled.statement,
            "MATCH (p:Person) WITH p MATCH (q:Person) RETURN p.name, q.name"
        );
    }

    #[test]
    fn spec_import_accepts_a_legacy_empty_property_bare_variable() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{"projections": [["expr", ["prop", "p", ""], null]]}],
            "mutations": [["set", "p", "age", ["lit", 30]]],
            "projections": [["field", "p", "name", null]]
        });
        let compiled = compile_cypher(&spec).expect("older export still imports");
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
        );
    }

    #[test]
    fn pipeline_scope_errors_use_the_item_keys() {
        let match_spec = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {
                    "paths": [[["node", "p", ["Person"]]]],
                    "where": ["label", "mystery", ["X"]]
                }},
                {"return": {"projections": [["field", "p", "name", null]]}}
            ]
        });
        let error = compile_cypher(&match_spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/pipeline/0/match/where/1"));

        let with_spec = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"with": {"projections": [["expr", ["ident", "mystery"], null]]}},
                {"return": {"projections": [["field", "p", "name", null]]}}
            ]
        });
        let error = compile_cypher(&with_spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/pipeline/1/with/projections/0/1/1"));
        assert!(
            error.message().contains("pipeline[1].with"),
            "{}",
            error.message()
        );
        assert!(
            !error.message().contains("with_clauses"),
            "{}",
            error.message()
        );

        let linear_spec = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"linear": ["let", "x", ["prop", "p", "age"]]},
                {"linear": ["filter", ["bin", "gt", ["ident", "mystery"], ["lit", 5]]]},
                {"return": {"projections": [["expr", ["ident", "x"], "x"]]}}
            ]
        });
        let error = compile_cypher(&linear_spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/pipeline/2/linear/1/2/1"));
    }

    #[test]
    fn union_rejects_a_nested_ordered_branch_at_its_pointer() {
        let flat = |variable: &str, label: &str| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", variable, [label]]]]}],
                "projections": [["field", variable, "name", "name"]]
            })
        };
        let ordered = json!({
            "spec_version": 1,
            "union": [flat("p", "A"), flat("q", "B")],
            "order_by": [[["ident", "name"], true]],
            "limit": 1
        });
        for (index, branches) in [
            (0, vec![ordered.clone(), flat("r", "C")]),
            (1, vec![flat("r", "C"), ordered.clone()]),
        ] {
            let spec = json!({"spec_version": 1, "union": branches});
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec);
            let expected = format!("/union/{index}");
            assert_eq!(error.path(), Some(expected.as_str()));
        }
    }

    #[test]
    fn union_rejects_branch_execution_mode() {
        let flat = |variable: &str, label: &str| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", variable, [label]]]]}],
                "projections": [["field", variable, "name", "name"]]
            })
        };
        for index in [0, 1] {
            let mut branches = vec![flat("p", "A"), flat("q", "B")];
            branches[index]["execution_mode"] = json!("explain");
            let spec = json!({"spec_version": 1, "union": branches});
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec);
            let expected = format!("/union/{index}/execution_mode");
            assert_eq!(error.path(), Some(expected.as_str()));
        }
    }

    #[test]
    fn union_root_order_by_rejects_the_property_form() {
        let flat = |variable: &str, label: &str| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", variable, [label]]]]}],
                "projections": [["field", variable, "name", "name"]]
            })
        };
        let spec = json!({
            "spec_version": 1,
            "union": [flat("p", "A"), flat("q", "B")],
            "order_by": [["name", "length", true]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/order_by/0"));
    }

    #[test]
    fn union_root_order_by_rejects_the_property_expression() {
        let flat = |variable: &str, label: &str| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", variable, [label]]]]}],
                "projections": [["field", variable, "name", "name"]]
            })
        };
        let spec = json!({
            "spec_version": 1,
            "union": [flat("p", "A"), flat("q", "B")],
            "order_by": [[["prop", "name", "length"], true]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/order_by/0"));
    }

    #[test]
    fn nested_union_empty_order_by_is_a_no_op() {
        let flat = |variable: &str, label: &str| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", variable, [label]]]]}],
                "projections": [["field", variable, "name", "name"]]
            })
        };
        let nested = json!({
            "spec_version": 1,
            "union": [flat("p", "A"), flat("q", "B")],
            "order_by": []
        });
        let spec = json!({
            "spec_version": 1,
            "union": [nested, flat("r", "C")]
        });
        let compiled = compile_cypher(&spec).expect("an empty nested ORDER BY is a no-op");
        assert!(!compiled.compiled.statement.contains("ORDER BY"));
    }

    #[test]
    fn pipeline_ending_in_with_is_rejected() {
        let spec = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"with": {"projections": [["expr", ["ident", "p"], null]]}}
            ]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/pipeline/1"));
        assert!(
            error
                .message()
                .contains("ending in WITH needs root projections"),
            "{}",
            error.message()
        );

        let terminated = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"with": {"projections": [["expr", ["ident", "p"], null]]}},
                {"mutation": ["set", "p", "age", ["lit", 1]]}
            ]
        });
        assert_eq!(
            compile_cypher(&terminated).unwrap().compiled.statement,
            "MATCH (p:Person) WITH p SET p.age = $__v0"
        );
    }

    #[test]
    fn pipeline_scope_after_dropping_with_names_the_with_item() {
        for tail in [
            json!([{"mutation": ["set", "p", "age", ["lit", 1]]}]),
            json!([{"return": {"projections": [["field", "p", "name", "name"]]}}]),
        ] {
            let mut pipeline = vec![
                json!({"match": {"paths": [[["node", "p", ["Person"]]]]}}),
                json!({"with": {"projections": [["expr", ["ident", "p"], "x"]]}}),
            ];
            pipeline.extend(tail.as_array().expect("tail list").iter().cloned());
            let spec = json!({"spec_version": 1, "pipeline": pipeline});
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec);
            assert!(
                error.message().contains("pipeline[1].with"),
                "{}",
                error.message()
            );
            assert!(
                !error.message().contains("with_clauses"),
                "{}",
                error.message()
            );
        }
    }

    #[test]
    fn pipeline_linear_load_csv_and_return_members_compile() {
        let linear = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"linear": ["let", "x", ["bin", "+", ["prop", "p", "age"], ["lit", 1]]]},
                {"linear": ["filter", ["bin", "gt", ["ident", "x"], ["lit", 5]]]},
                {"return": {"projections": [["expr", ["ident", "x"], "x"]]}}
            ]
        });
        assert_eq!(
            compile_cypher(&linear).unwrap().compiled.statement,
            "MATCH (p:Person) WITH *, p.age + $__v0 AS x WHERE x > $__v1 RETURN x AS x"
        );

        let load_csv = json!({
            "spec_version": 1,
            "pipeline": [
                {"load_csv": ["file:///people.csv", true, "row"]},
                {"return": {"projections": [["field", "row", "name", "name"]]}}
            ]
        });
        assert_eq!(
            compile_cypher(&load_csv).unwrap().compiled.statement,
            "LOAD CSV WITH HEADERS FROM $__v0 AS row RETURN row.name AS name"
        );

        let return_members = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"return": {
                    "projections": [["field", "p", "name", "name"]],
                    "distinct": true,
                    "order_by": [[["ident", "name"], false]],
                    "skip": 2,
                    "limit": 3
                }}
            ]
        });
        assert_eq!(
            compile_cypher(&return_members).unwrap().compiled.statement,
            "MATCH (p:Person) RETURN DISTINCT p.name AS name ORDER BY name DESC SKIP 2 LIMIT 3"
        );
    }

    #[test]
    fn pipeline_branch_inside_a_union_compiles() {
        let pipeline_branch = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"with": {"projections": [["expr", ["ident", "p"], null]]}},
                {"match": {"paths": [[["node", "q", ["Person"]]]]}},
                {"return": {"projections": [["field", "p", "name", "name"]]}}
            ]
        });
        let flat_branch = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "r", ["Employee"]]]]}],
            "projections": [["field", "r", "name", "name"]]
        });
        for branches in [
            json!([pipeline_branch.clone(), flat_branch.clone()]),
            json!([flat_branch.clone(), pipeline_branch.clone()]),
        ] {
            let spec = json!({"spec_version": 1, "union": branches});
            let compiled = compile_cypher(&spec).expect("pipeline branch compiles");
            assert!(
                compiled
                    .compiled
                    .statement
                    .contains("WITH p MATCH (q:Person)"),
                "{}",
                compiled.compiled.statement
            );
        }
    }

    #[test]
    fn pipeline_spec_builds_and_compiles() {
        let spec = json!({
            "spec_version": 1,
            "pipeline": [
                {"match": {"paths": [[["node", "p", ["Person"]]]]}},
                {"with": {"projections": [["expr", ["ident", "p"], null]]}},
                {"match": {"paths": [[["node", "q", ["Person"]]]]}},
                {"return": {"projections": [
                    ["field", "p", "name", null],
                    ["field", "q", "name", null]
                ]}}
            ]
        });
        let compiled =
            crate::spec::compile(&spec, "cypher", &SpecCompileOptions::default()).unwrap();
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) WITH p MATCH (q:Person) RETURN p.name, q.name"
        );
    }

    #[test]
    fn union_spec_reports_a_column_mismatch_at_its_branch() {
        let spec = json!({
            "spec_version": 1,
            "union": [
                {
                    "spec_version": 1,
                    "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                    "projections": [["field", "p", "name", "name"]]
                },
                {
                    "spec_version": 1,
                    "matches": [{"paths": [[["node", "q", ["Employee"]]]]}],
                    "projections": [["field", "q", "name", "other"]]
                }
            ]
        });
        let error = build_query(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/union/1"));
        assert!(error.to_string().contains("UNION branch 2"), "{error}");
    }

    #[test]
    fn non_object_document_reports_the_root() {
        let error = build_query(&json!(["spec_version", 1])).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some(""));
        assert!(
            error
                .message()
                .contains("expected a query spec object (dict), got array")
        );
    }

    #[test]
    fn nested_error_keeps_the_json_pointer() {
        let mut spec = base_spec();
        spec["matches"][0]["paths"][0][0][0] = json!("vertex");
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/matches/0/paths/0/0/0"));
        assert!(error.message().contains("Unknown path step tag: 'vertex'"));
    }

    #[test]
    fn non_string_key_is_reported_at_the_containing_object() {
        let mut spec = serde_json::Map::new();
        spec.insert("spec_version".to_string(), json!(1));
        spec.insert(encode_non_string_key("number"), json!("x"));
        let error = build_query(&Value::Object(spec)).unwrap_err();
        assert_eq!(error.path(), Some(""));
        assert!(error.message().contains("object keys must be strings"));
        assert!(error.message().contains("got number"));
    }

    #[test]
    fn unsupported_dialect_has_no_path() {
        let error = compile(
            &base_spec(),
            "sparql",
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedDialect);
        assert_eq!(error.path(), None);
        assert!(
            error
                .message()
                .contains("Unsupported query dialect: 'sparql'")
        );
    }

    #[test]
    fn cypher_path_mode_warning_is_returned() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "path_mode": "trail",
                "paths": [[["node", "p", ["Person"]]]]
            }],
            "projections": [["field", "p", "name", null]]
        });
        let result = compile_cypher(&spec).unwrap();
        assert_eq!(result.compiled.statement, "MATCH (p:Person) RETURN p.name");
        assert_eq!(result.warnings.len(), 1);
        assert!(
            result.warnings[0].contains("does not support explicit path search modes"),
            "{:?}",
            result.warnings
        );
    }

    #[test]
    fn falkordb_path_mode_warning_is_returned() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "path_mode": "trail",
                "paths": [[["node", "p", ["Person"]]]]
            }],
            "projections": [["field", "p", "name", null]]
        });
        let result = compile_dialect(&spec, "falkordb").unwrap();
        assert_eq!(result.compiled.statement, "MATCH (p:Person) RETURN p.name");
        assert_eq!(result.warnings.len(), 1);
        assert!(
            result.warnings[0].contains("does not support explicit path search modes"),
            "{:?}",
            result.warnings
        );
    }

    #[test]
    fn duckpgq_multi_hop_quantifier_is_rejected_without_warnings() {
        let multi_hop = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[
                    ["node", "p", ["Person"]],
                    ["edge", "outgoing", ["KNOWS"], "k", 1, 3],
                    ["node", "q", ["Person"]]
                ]]
            }],
            "projections": [["field", "p", "name", "a"]]
        });
        let error = compile_dialect(&multi_hop, "duckpgq").unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
        assert!(
            error
                .to_string()
                .contains("Multi-hop variable-length path quantifier"),
            "{error}"
        );
        assert!(
            error.warnings().is_empty(),
            "a rejected multi-hop spec compile must not carry warnings: {:?}",
            error.warnings()
        );

        let unbounded = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[
                    ["node", "p", ["Person"]],
                    ["edge", "outgoing", ["KNOWS"], "k", 1, "unbounded"],
                    ["node", "q", ["Person"]]
                ]]
            }],
            "projections": [["field", "p", "name", "a"]]
        });
        let error = compile_dialect(&unbounded, "duckpgq").unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
        assert!(
            error.warnings().is_empty(),
            "a failed unbounded spec compile must not carry warnings: {:?}",
            error.warnings()
        );
    }

    fn compile_dialect(spec: &Value, dialect: &str) -> Result<SpecCompileResult, SpecError> {
        compile(
            spec,
            dialect,
            &SpecCompileOptions {
                use_cache: false,
                ..SpecCompileOptions::default()
            },
        )
    }

    #[test]
    fn pagination_parameters_compile_in_every_dialect() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["field", "p", "name", null]],
            "skip": ["param", "s"],
            "limit": ["param", "$l"]
        });
        let cases = [
            ("cypher", "MATCH (p:Person) RETURN p.name SKIP $s LIMIT $l"),
            (
                "age",
                "SELECT * FROM cypher('age_graph', $$ MATCH (p:Person) RETURN p.name SKIP $s LIMIT $l $$, %s) AS (\"name\" agtype)",
            ),
            (
                "iso_gql",
                "MATCH (p:Person) RETURN p.name OFFSET $s LIMIT $l",
            ),
            (
                "sql_pgq",
                "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\")) LIMIT $l OFFSET $s",
            ),
            (
                "duckpgq",
                "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\")) LIMIT $l OFFSET $s",
            ),
        ];
        for (dialect, statement) in cases {
            let compiled = compile_dialect(&spec, dialect).unwrap();
            assert_eq!(compiled.compiled.statement, statement, "{dialect}");
            assert!(compiled.compiled.parameters.is_empty(), "{dialect}");
        }
    }

    #[test]
    fn pagination_parameters_compile_inside_with() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{
                "projections": [["field", "p", "name", "n"]],
                "skip": ["param", "ws"],
                "limit": ["param", "wl"]
            }],
            "projections": [["expr", ["ident", "n"], null]],
            "skip": ["param", "s"],
            "limit": ["param", "l"]
        });
        let compiled = compile_cypher(&spec).unwrap();
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) WITH p.name AS n SKIP $ws LIMIT $wl RETURN n SKIP $s LIMIT $l"
        );
    }

    #[test]
    fn malformed_pagination_parameter_reports_its_pointer() {
        let base = base_spec();
        let cases = [
            (json!(["param"]), "/limit"),
            (json!(["param", 1]), "/limit/1"),
            (json!(["param", ""]), "/limit/1"),
            (json!(["param", "l", null]), "/limit/2"),
            (json!(["lit", "l"]), "/limit/0"),
        ];
        for (value, pointer) in cases {
            let mut spec = base.clone();
            spec["limit"] = value.clone();
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec, "{value}");
            assert_eq!(error.path(), Some(pointer), "{value}");
        }

        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{
                "projections": [["field", "p", "name", "n"]],
                "skip": ["param"]
            }],
            "projections": [["expr", ["ident", "n"], null]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.path(), Some("/with_clauses/0/skip"));
    }

    #[test]
    fn depth_limit_is_enforced_for_expression_trees() {
        let mut expression = json!(["lit", 1]);
        for _ in 0..260 {
            expression = json!(["bin", "+", expression, ["lit", 1]]);
        }
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]], "where": [expression]}],
            "projections": [["field", "p", "name", null]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert!(
            error
                .message()
                .contains("Maximum AST expression recursion depth exceeded")
        );
    }

    #[test]
    fn distinct_return_order_by_repeats_a_projected_field() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["field", "p", "city", null]],
            "distinct": true,
            "order_by": [["p", "city", true]]
        });
        let result = compile_cypher(&spec).unwrap();
        assert_eq!(
            result.compiled.statement,
            "MATCH (p:Person) RETURN DISTINCT p.city ORDER BY p.city ASC"
        );
    }

    #[test]
    fn distinct_return_order_by_accepts_a_projected_subexpression() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["field", "p", "city", null]],
            "distinct": true,
            "order_by": [[["bin", "+", ["prop", "p", "city"], ["lit", 1]], true]]
        });
        let result = compile_cypher(&spec).unwrap();
        assert_eq!(
            result.compiled.statement,
            "MATCH (p:Person) RETURN DISTINCT p.city ORDER BY p.city + $__v0 ASC"
        );
    }

    #[test]
    fn distinct_return_order_by_rejects_an_unprojected_field() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["field", "p", "city", null]],
            "distinct": true,
            "order_by": [["p", "age", true]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/order_by/0/0"));
    }

    #[test]
    fn aggregating_return_order_by_repeats_a_projected_field() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [
                ["field", "p", "city", null],
                ["agg", "p", "*", "count", "c"]
            ],
            "order_by": [["p", "city", true]]
        });
        let result = compile_cypher(&spec).unwrap();
        assert_eq!(
            result.compiled.statement,
            "MATCH (p:Person) RETURN p.city, COUNT(p) AS c ORDER BY p.city ASC"
        );
    }

    #[test]
    fn aggregating_return_order_by_repeats_a_projected_aggregation() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["agg", "p", "*", "count", "c"]],
            "order_by": [[["fn", "count", [["ident", "p"]]], true]]
        });
        let result = compile_cypher(&spec).unwrap();
        assert_eq!(
            result.compiled.statement,
            "MATCH (p:Person) RETURN COUNT(p) AS c ORDER BY count(p) ASC"
        );
    }

    #[test]
    fn distinct_with_order_by_and_where_repeat_a_projected_field() {
        let order_spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{
                "distinct": true,
                "projections": [["field", "p", "city", "city"]],
                "order_by": [["p", "city", true]]
            }],
            "projections": [["expr", ["ident", "city"], null]]
        });
        let result = compile_cypher(&order_spec).unwrap();
        assert_eq!(
            result.compiled.statement,
            "MATCH (p:Person) WITH DISTINCT p.city AS city ORDER BY p.city ASC RETURN city"
        );

        let where_spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{
                "distinct": true,
                "projections": [["field", "p", "city", "city"]],
                "where": [["unary", "is_not_null", ["prop", "p", "city"]]]
            }],
            "projections": [["expr", ["ident", "city"], null]]
        });
        let result = compile_cypher(&where_spec).unwrap();
        assert_eq!(
            result.compiled.statement,
            "MATCH (p:Person) WITH p WHERE p.city IS NOT NULL WITH DISTINCT p.city AS city RETURN city"
        );
    }

    #[test]
    fn distinct_with_order_by_and_where_reject_an_unprojected_field() {
        let order_spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{
                "distinct": true,
                "projections": [["field", "p", "city", "city"]],
                "order_by": [["p", "age", true]]
            }],
            "projections": [["expr", ["ident", "city"], null]]
        });
        let error = compile_cypher(&order_spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/with_clauses/0/order_by/0/0"));

        let where_spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "with_clauses": [{
                "distinct": true,
                "projections": [["field", "p", "city", "city"]],
                "where": [["unary", "is_not_null", ["prop", "p", "age"]]]
            }],
            "projections": [["expr", ["ident", "city"], null]]
        });
        let error = compile_cypher(&where_spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/with_clauses/0/where/0/2/1"));
    }

    #[test]
    fn missing_spec_revision_means_revision_one() {
        let spec = base_spec();
        assert_eq!(spec.get("spec_revision"), None);
        let compiled = compile_cypher(&spec).unwrap();
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) RETURN p.name AS n"
        );
    }

    #[test]
    fn current_spec_revision_is_accepted_at_every_nested_level() {
        let spec = json!({
            "spec_version": 1,
            "spec_revision": 1,
            "matches": [{
                "spec_version": 1,
                "spec_revision": 1,
                "paths": [[["node", "p", ["Person"]]]],
                "where": [["bin", "gt", ["prop", "p", "age"], ["lit", 21]]]
            }],
            "with_clauses": [{
                "spec_version": 1,
                "spec_revision": 1,
                "projections": [["field", "p", "name", "n"]]
            }],
            "projections": [["expr", {"spec_version": 1, "spec_revision": 1, "expr": ["ident", "n"]}, null]]
        });
        let compiled = compile_cypher(&spec).unwrap();
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) WHERE p.age > $__v0 WITH p.name AS n RETURN n"
        );
    }

    #[test]
    fn newer_spec_revision_is_rejected_with_the_supported_revision() {
        let mut spec = base_spec();
        spec["spec_revision"] = json!(2);
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/spec_revision"));
        assert!(
            error
                .message()
                .contains("requires Query Spec revision 2; this Voyager supports up to revision 1"),
            "{}",
            error.message()
        );

        let nested = json!({
            "spec_version": 1,
            "matches": [{
                "spec_revision": 2,
                "paths": [[["node", "p", ["Person"]]]]
            }],
            "projections": [["field", "p", "name", null]]
        });
        let error = compile_cypher(&nested).unwrap_err();
        assert_eq!(error.path(), Some("/matches/0/spec_revision"));
        assert!(error.message().contains("requires Query Spec revision 2"));
    }

    #[test]
    fn non_integer_or_smaller_spec_revision_is_rejected() {
        for revision in [json!(0), json!(-1), json!(1.5), json!("1"), json!(true)] {
            let mut spec = base_spec();
            spec["spec_revision"] = revision.clone();
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec, "{revision}");
            assert_eq!(error.path(), Some("/spec_revision"), "{revision}");
        }
    }

    #[test]
    fn non_canonical_edge_directions_are_rejected_with_the_canonical_form() {
        let aliases = [
            ("out", "outgoing"),
            ("->", "outgoing"),
            ("in", "incoming"),
            ("<-", "incoming"),
            ("both", "undirected"),
            ("-", "undirected"),
            ("--", "undirected"),
        ];
        for (alias, canonical) in aliases {
            let spec = json!({
                "spec_version": 1,
                "matches": [{"paths": [[
                    ["node", "a", ["Person"]],
                    ["edge", alias, ["KNOWS"]],
                    ["node", "b", ["Person"]]
                ]]}],
                "projections": [["field", "a", "name", null]]
            });
            let error = compile_cypher(&spec).unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec, "{alias}");
            assert_eq!(error.path(), Some("/matches/0/paths/0/1/1"), "{alias}");
            assert!(
                error
                    .message()
                    .contains(&format!("use \"{canonical}\" instead of \"{alias}\"")),
                "{alias}: {}",
                error.message()
            );
        }
    }

    #[test]
    fn canonical_edge_directions_still_compile() {
        for direction in ["outgoing", "incoming", "undirected"] {
            let spec = json!({
                "spec_version": 1,
                "matches": [{"paths": [[
                    ["node", "a", ["Person"]],
                    ["edge", direction, ["KNOWS"]],
                    ["node", "b", ["Person"]]
                ]]}],
                "projections": [["field", "a", "name", null]]
            });
            compile_cypher(&spec).unwrap_or_else(|error| panic!("{direction}: {error}"));
        }
    }

    #[test]
    fn root_offset_is_rejected_in_favour_of_skip() {
        let mut spec = base_spec();
        spec["offset"] = json!(2);
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/offset"));
        assert!(
            error
                .message()
                .contains("use \"skip\" instead of \"offset\""),
            "{}",
            error.message()
        );

        let mut spec = base_spec();
        spec["skip"] = json!(2);
        let compiled = compile_cypher(&spec).unwrap();
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) RETURN p.name AS n SKIP 2"
        );
    }

    #[test]
    fn alias_is_rejected_outside_projections_but_accepted_inside_them() {
        let spec = json!({
            "spec_version": 1,
            "matches": [{
                "paths": [[["node", "p", ["Person"]]]],
                "where": ["bin", "eq", ["alias", ["lit", 1], "one"], ["lit", 1]]
            }],
            "projections": [["field", "p", "name", null]]
        });
        let error = compile_cypher(&spec).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert_eq!(error.path(), Some("/matches/0/where/2"));
        assert!(
            error
                .message()
                .contains("only accepted inside a projection"),
            "{}",
            error.message()
        );

        let spec = json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["expr", ["alias", ["lit", 1], "one"], null]]
        });
        let compiled = compile_cypher(&spec).unwrap();
        assert_eq!(
            compiled.compiled.statement,
            "MATCH (p:Person) RETURN $__v0 AS one"
        );
    }

    #[test]
    fn depth_limit_survives_subquery_reentry() {
        // The test thread's default stack is smaller than the recursion budget;
        // run on a normal application-sized stack, like the Python caller does.
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let mut nested = json!({
                    "spec_version": 1,
                    "matches": [{"paths": [[["node", "n", ["Person"]]]]}]
                });
                for _ in 0..300 {
                    nested = json!({
                        "spec_version": 1,
                        "matches": [{
                            "paths": [[["node", "n", ["Person"]]]],
                            "where": [["exists", nested]]
                        }]
                    });
                }
                let spec = json!({
                    "spec_version": 1,
                    "matches": [{
                        "paths": [[["node", "n", ["Person"]]]],
                        "where": [["exists", nested]]
                    }]
                });
                let error = compile_cypher(&spec).unwrap_err();
                assert!(
                    error
                        .message()
                        .contains("Maximum AST expression recursion depth exceeded")
                );
            })
            .expect("spawn deep-spec test")
            .join()
            .expect("deep-spec test");
    }
}
