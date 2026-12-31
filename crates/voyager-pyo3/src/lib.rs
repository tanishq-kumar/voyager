//! Python PyO3 bindings and Apache Arrow bridge for Voyager OGM.

mod errors;
mod governance;
mod ident;
mod lex;
mod stream_schema;
mod uri;
mod values;

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use pyo3::exceptions::{
    PyRuntimeError, PyStopAsyncIteration, PyStopIteration, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyDate, PyDateTime, PyDelta, PyDict, PyFloat, PyInt, PyList, PyString, PyTime, PyTuple,
};

pub(crate) use errors::{
    VoyagerError, core_err_to_py, ddl_err_to_py as to_py_schema_err, emit_driver_warnings,
    emit_user_warning, make_input_value_err, make_native_transaction_err,
    make_unexpected_option_err, make_voyager_err, net_err_to_py,
    spec_err_to_py as spec_error_to_py, spec_export_err_to_py as map_spec_export_error,
};
use values::{
    py_dict_to_params, py_string_to_rust, record_batch_to_py_dicts, result_rows_to_py_dicts,
};

/// Thread-safe cooperative cancellation handle for native queries, streams, and transactions.
#[pyclass(name = "CancelHandle", from_py_object)]
#[derive(Clone)]
pub struct PyCancelHandle {
    inner: voyager_drivers::CancelHandle,
}

#[pymethods]
impl PyCancelHandle {
    #[new]
    fn new() -> Self {
        Self {
            inner: voyager_drivers::CancelHandle::new(),
        }
    }

    /// Triggers cancellation and wakes any waiting async query or stream.
    fn cancel(&self) -> bool {
        self.inner.cancel()
    }

    /// Returns `true` if cancellation has been requested.
    #[getter]
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

fn build_execute_options<'py>(
    database: Option<String>,
    timeout: Option<f64>,
    tx_metadata: Option<Bound<'py, PyDict>>,
    bookmarks: Option<Bound<'py, PyAny>>,
    cancel: Option<PyCancelHandle>,
    read_only: Option<bool>,
) -> PyResult<voyager_drivers::ExecuteOptions> {
    let mut opts = voyager_drivers::ExecuteOptions::new();
    opts.database = database;
    if let Some(secs) = timeout {
        if !secs.is_finite() || secs <= 0.0 {
            return Err(make_input_value_err(
                "timeout must be a positive finite number of seconds or None",
            ));
        }
        let duration = std::time::Duration::try_from_secs_f64(secs)
            .map_err(|_| make_input_value_err("timeout value is out of range"))?;
        if duration.is_zero() {
            return Err(make_input_value_err(
                "timeout must be a positive finite number of seconds or None",
            ));
        }
        opts.timeout = Some(duration);
    }
    if let Some(meta_dict) = tx_metadata {
        opts.tx_metadata = Some(py_dict_to_params(Some(meta_dict))?);
    }
    if let Some(bm_any) = bookmarks {
        if bm_any.is_instance_of::<PyString>() || bm_any.is_instance_of::<pyo3::types::PyBytes>() {
            return Err(make_input_value_err(
                "bookmarks must be a sequence of strings, not str or bytes",
            ));
        }
        let mut bm_vec = Vec::new();
        for item in bm_any.try_iter()? {
            let item = item?;
            let s = item
                .extract::<String>()
                .map_err(|_| make_input_value_err("each bookmark must be a string"))?;
            bm_vec.push(s);
        }
        opts.bookmarks = Some(bm_vec);
    }
    if let Some(ch) = cancel {
        opts.cancel = Some(ch.inner);
    }
    opts.read_only = read_only;
    Ok(opts)
}

fn execute_options_from_kwargs<'py>(
    kwargs: Option<Bound<'py, PyDict>>,
) -> PyResult<voyager_drivers::ExecuteOptions> {
    let mut database = None;
    let mut timeout = None;
    let mut tx_metadata = None;
    let mut bookmarks = None;
    let mut cancel = None;
    let mut read_only = None;
    if let Some(dict) = kwargs {
        for (key, value) in dict.iter() {
            match key.extract::<&str>()? {
                "database" => database = value.extract::<Option<String>>()?,
                "timeout" => timeout = value.extract::<Option<f64>>()?,
                "tx_metadata" => tx_metadata = value.extract::<Option<Bound<'py, PyDict>>>()?,
                "bookmarks" => bookmarks = value.extract::<Option<Bound<'py, PyAny>>>()?,
                "cancel" => {
                    cancel = value
                        .extract::<Option<PyRef<'py, PyCancelHandle>>>()
                        .map(|opt| opt.map(|handle| handle.clone()))?
                }
                "read_only" => read_only = value.extract::<Option<bool>>()?,
                other => {
                    return Err(make_unexpected_option_err(other));
                }
            }
        }
    }
    build_execute_options(database, timeout, tx_metadata, bookmarks, cancel, read_only)
}
/// Path to an element of a Python builder argument.
///
/// Paths are built while descending into the argument so an error does not have
/// to reconstruct its location: [`SpecPath::key`] appends an object member and
/// [`SpecPath::index`] appends an array index. `/` and `~` are escaped as `~1`
/// and `~0`, matching JSON Pointer. The root is the empty string.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SpecPath {
    pointer: String,
}

impl SpecPath {
    fn fluent() -> Self {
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
}

/// JSON type name for a Python value, used in spec error messages.
///
/// Spec authors write JSON, so messages say `number`, `string`, `array`, and so
/// on instead of leaking a Python type repr such as `<class 'int'>`.
fn json_type_name(val: &Bound<'_, PyAny>) -> &'static str {
    if val.is_none() {
        "null"
    } else if val.is_instance_of::<PyBool>() {
        "boolean"
    } else if val.is_instance_of::<PyInt>() || val.is_instance_of::<PyFloat>() {
        "number"
    } else if val.is_instance_of::<PyString>() {
        "string"
    } else if val.is_instance_of::<PyList>() || val.is_instance_of::<PyTuple>() {
        "array"
    } else if val.is_instance_of::<PyDict>() {
        "object"
    } else {
        "value"
    }
}

/// Returns the Python class name for an unsupported value, so a coded error can
/// name the type the caller passed instead of the generic JSON `value`.
fn python_type_name(val: &Bound<'_, PyAny>) -> String {
    val.get_type()
        .name()
        .map(|name| name.to_string())
        .unwrap_or_else(|_| "object".to_string())
}

/// Renders a scalar Python value the way JSON spells it, for error messages.
///
/// Containers and arbitrary objects fall back to their JSON type name, so a
/// Python `repr` (single quotes, tuple parentheses) never leaks into a spec
/// message.
fn render_json_scalar(val: &Bound<'_, PyAny>) -> Option<String> {
    if val.is_none() {
        Some("null".to_string())
    } else if let Ok(boolean) = val.extract::<bool>() {
        Some(boolean.to_string())
    } else if let Ok(integer) = val.extract::<i64>() {
        Some(integer.to_string())
    } else if let Ok(float) = val.extract::<f64>() {
        Some(float.to_string())
    } else if val.is_instance_of::<PyString>() {
        val.extract::<String>()
            .ok()
            .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
    } else {
        None
    }
}

/// Structural error for a fluent builder argument.
fn path_error(_path: &SpecPath, msg: impl Into<String>) -> PyErr {
    make_voyager_err(voyager_ogm::ErrorCode::InvalidClause, msg)
}

/// Value error for a fluent builder argument.
fn path_value_error(_path: &SpecPath, msg: impl Into<String>) -> PyErr {
    PyValueError::new_err(msg.into())
}

/// Value error for the typed-literal spec descriptors, which callers match on
/// the coded `INVALID_CLAUSE` error instead of a plain `ValueError`.
fn typed_literal_path_error(_path: &SpecPath, msg: impl Into<String>) -> PyErr {
    make_voyager_err(voyager_ogm::ErrorCode::InvalidClause, msg.into())
}

/// Extracts a Python value for a fluent builder argument.
fn extract_required<'a, 'py, T>(
    val: &'a Bound<'py, PyAny>,
    _path: &SpecPath,
    expected: &str,
) -> PyResult<T>
where
    T: pyo3::FromPyObject<'a, 'py>,
{
    val.extract::<T>().map_err(|_| {
        let msg = format!("expected {expected}, got {}", json_type_name(val));
        PyTypeError::new_err(msg)
    })
}

/// Extracts a string whose UTF-8 conversion names the offending input on a
/// lone UTF-16 surrogate. Non-strings fall through to PyO3's original
/// `String` extraction so its error type and message are preserved.
fn extract_utf8_string(val: &Bound<'_, PyAny>, what: &str) -> PyResult<String> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, what)
    } else {
        val.extract::<String>()
    }
}

/// Extracts a sequence of strings. Lone-surrogate string elements are rejected
/// with the shared coded error; any other failure is reported by the original
/// `Vec<String>` extractor so PyO3's message is unchanged.
fn extract_utf8_string_list(val: &Bound<'_, PyAny>, what: &str) -> PyResult<Vec<String>> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, what)?;
        return val.extract::<Vec<String>>();
    }
    if val.is_instance_of::<pyo3::types::PyBytes>() {
        return val.extract::<Vec<String>>();
    }
    let items = val.extract::<Vec<Bound<'_, PyAny>>>()?;
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        match item.cast::<PyString>() {
            Ok(s) => strings.push(py_string_to_rust(s, what)?),
            Err(_) => strings.push(item.extract::<String>()?),
        }
    }
    Ok(strings)
}

/// Custom PyO3 extractor for fluent query-builder string arguments.
fn extract_query_string(val: &Bound<'_, PyAny>) -> PyResult<String> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, "Query string")
    } else {
        val.extract::<String>()
    }
}

/// Custom PyO3 extractor for optional fluent query-builder string arguments.
fn extract_query_optional_string(val: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    if val.is_none() {
        Ok(None)
    } else {
        extract_query_string(val).map(Some)
    }
}

/// Custom PyO3 extractor for fluent label/type/alias list arguments.
fn extract_query_string_list(val: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    extract_utf8_string_list(val, "Query string list")
}

/// Custom PyO3 extractor for optional fluent label/type/alias list arguments.
fn extract_query_optional_string_list(val: &Bound<'_, PyAny>) -> PyResult<Option<Vec<String>>> {
    if val.is_none() {
        Ok(None)
    } else {
        extract_query_string_list(val).map(Some)
    }
}

/// Custom PyO3 extractor for schema registration string arguments.
fn extract_schema_string(val: &Bound<'_, PyAny>) -> PyResult<String> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, "Schema string")
    } else {
        val.extract::<String>()
    }
}

/// Custom PyO3 extractor for optional schema registration string arguments.
fn extract_schema_optional_string(val: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    if val.is_none() {
        Ok(None)
    } else {
        extract_schema_string(val).map(Some)
    }
}

/// Custom PyO3 extractor for schema registration label list arguments.
fn extract_schema_string_list(val: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    extract_utf8_string_list(val, "Schema label")
}

/// Extracts a bulk query label string or list of labels.
fn extract_bulk_labels(labels: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    if let Ok(s) = labels.cast::<PyString>() {
        return py_string_to_rust(s, "Bulk label").map(|s| vec![s]);
    }
    extract_utf8_string_list(labels, "Bulk label")
}

/// Custom PyO3 extractor for optional schema registration label list arguments.
fn extract_schema_optional_string_list(val: &Bound<'_, PyAny>) -> PyResult<Option<Vec<String>>> {
    if val.is_none() {
        Ok(None)
    } else {
        extract_schema_string_list(val).map(Some)
    }
}

/// Extracts a required string at a Query Spec or fluent path position.
fn extract_required_string(
    val: &Bound<'_, PyAny>,
    _path: &SpecPath,
    expected: &str,
) -> PyResult<String> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, expected)
    } else {
        Err(PyTypeError::new_err(format!(
            "expected {expected}, got {}",
            json_type_name(val)
        )))
    }
}

/// Extracts a nullable required string position, preserving `None`.
fn extract_required_optional_string(
    val: &Bound<'_, PyAny>,
    path: &SpecPath,
    expected: &str,
) -> PyResult<Option<String>> {
    if val.is_none() {
        Ok(None)
    } else {
        extract_required_string(val, path, expected).map(Some)
    }
}

/// Extracts a required string-list position at a Query Spec or fluent path.
fn extract_required_string_list(
    val: &Bound<'_, PyAny>,
    _path: &SpecPath,
    expected: &str,
) -> PyResult<Vec<String>> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, expected)?;
    }
    let items: Vec<Bound<'_, PyString>> = val.extract().map_err(|_| {
        PyTypeError::new_err(format!("expected {expected}, got {}", json_type_name(val)))
    })?;
    items
        .iter()
        .map(|s| py_string_to_rust(s, expected))
        .collect()
}

/// Extracts an optional string where main used `extract::<String>().ok()`: a
/// lone-surrogate string is rejected while every other non-string keeps the
/// previous `None` default.
fn extract_optional_string_lenient(val: &Bound<'_, PyAny>, what: &str) -> PyResult<Option<String>> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, what).map(Some)
    } else {
        Ok(val.extract::<String>().ok())
    }
}

/// Extracts a schema string value, propagating the shared surrogate error.
fn schema_value_string(val: &Bound<'_, PyAny>, what: &str) -> PyResult<String> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, what)
    } else {
        val.extract::<String>()
    }
}

/// Extracts an optional schema string value where main used `extract().ok()`:
/// lone surrogates are rejected while non-string values keep the previous
/// lenient `None` fallback.
fn schema_optional_string_value(val: &Bound<'_, PyAny>, what: &str) -> PyResult<Option<String>> {
    extract_optional_string_lenient(val, what)
}

/// Extracts an optional schema string with strict `Option<String>` extraction:
/// `None` stays `None` while any other non-string keeps PyO3's original
/// `TypeError` and message.
fn schema_optional_string_strict_value(
    val: &Bound<'_, PyAny>,
    what: &str,
) -> PyResult<Option<String>> {
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, what).map(Some)
    } else {
        val.extract::<Option<String>>()
    }
}

/// Materializes a sequence once and converts its string items to Rust strings.
///
/// Returns `Ok(None)` when `val` is not a sequence or contains any non-string
/// item; lone-surrogate strings anywhere in the materialized sequence still
/// raise the shared `INVALID_INPUT` error.
fn schema_sequence_strings(val: &Bound<'_, PyAny>, what: &str) -> PyResult<Option<Vec<String>>> {
    let Ok(items) = val.extract::<Vec<Bound<'_, PyAny>>>() else {
        return Ok(None);
    };
    let mut strings = Vec::with_capacity(items.len());
    let mut all_strings = true;
    for item in items {
        if let Ok(s) = item.cast::<PyString>() {
            strings.push(py_string_to_rust(s, what)?);
        } else {
            all_strings = false;
        }
    }
    if all_strings {
        Ok(Some(strings))
    } else {
        Ok(None)
    }
}

/// Extracts a schema string-or-list-of-strings value, rejecting lone surrogates.
fn schema_string_or_list_value(val: &Bound<'_, PyAny>, what: &str) -> PyResult<Vec<String>> {
    if val.is_none() {
        return Ok(Vec::new());
    }
    if let Ok(s) = val.cast::<PyString>() {
        return py_string_to_rust(s, what).map(|s| vec![s]);
    }
    Ok(schema_sequence_strings(val, what)?.unwrap_or_default())
}

/// Extracts an optional schema string list, propagating surrogate errors while
/// preserving the previous lenient fallback for non-list values.
fn schema_optional_string_list_value(
    val: &Bound<'_, PyAny>,
    what: &str,
) -> PyResult<Option<Vec<String>>> {
    if val.is_none() {
        return Ok(None);
    }
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, what)?;
        return Ok(None);
    }
    schema_sequence_strings(val, what)
}

use voyager_ogm::ast::{
    AggregationFunc, BinaryOp, Direction, LabelExpression, LiteralValue, MapProjectionElement,
    NodeHandle, QueryAstArena, UnaryOp,
};
use voyager_ogm::builder::{
    MergeRelationshipProperties, QueryBuilder, RelationshipBatchSpec, RelationshipConnectSpec,
    RelationshipDisconnectSpec, RelationshipEndpoint, RelationshipNavigationSpec, SelectInLoadSpec,
};
use voyager_ogm::compile::{CompileOptions, Dialect};
use voyager_ogm::optimizer::OptimizationLevel;
use voyager_ogm::schema::{
    ConformanceReport, DEFAULT_VECTOR_DIMENSIONS, DdlDialect, FieldDescriptor, FieldType,
    FullTextIndexConfig, IndexType, ModelBinding, NodeSchema, RelationshipDeclaration,
    RelationshipSchema, SchemaRegistry, VectorIndexConfig, VectorSimilarity,
    adapt_tantivy_query as core_adapt_tantivy_query,
    canonical_fulltext_index_name as core_canonical_fulltext_index_name,
    canonical_vector_index_name as core_canonical_vector_index_name, global_schema_registry,
    resolve_fulltext_search as core_resolve_fulltext_search,
};
use voyager_ogm::schema_diff::{EngineTarget, SchemaDiff};
use voyager_ogm::schema_ir::{DeclaredModelExtras, SchemaDocument};
use voyager_ogm::spec::export::{SpecValue, spec_from_ast};
use voyager_ogm::topology::GraphTopology;
use voyager_ogm::visitor::CompiledQuery;

fn compiled_query_to_py_dict<'py>(
    py: Python<'py>,
    compiled: &CompiledQuery,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("statement", &compiled.statement)?;

    let params_dict = PyDict::new(py);
    for (k, v) in &compiled.parameters {
        params_dict.set_item(k, literal_to_py(v, py)?)?;
    }
    dict.set_item("parameters", params_dict)?;
    dict.set_item("execution_mode", compiled.execution_mode.as_str())?;

    let cols_list = PyList::empty(py);
    for col in &compiled.columns {
        let col_dict = PyDict::new(py);
        col_dict.set_item("name", &col.name)?;
        col_dict.set_item("alias", &col.alias)?;
        cols_list.append(col_dict)?;
    }
    dict.set_item("columns", cols_list)?;
    dict.set_item("contains_mutation", compiled.contains_mutation)?;
    dict.set_item(
        "contains_destructive_mutation",
        compiled.contains_destructive_mutation,
    )?;
    dict.set_item("mutation_clause", &compiled.mutation_clause)?;
    dict.set_item("destructive_clause", &compiled.destructive_clause)?;

    Ok(dict)
}

/// Returns whether an ISO-8601 time or date-time text carries a UTC offset.
///
/// A Python `time` with a `zoneinfo.ZoneInfo` has a `tzinfo` object but no
/// offset in `isoformat()` because there is no date to resolve it; treat that
/// value as a local time instead of a zoned time with a missing offset.
fn iso_text_has_offset(iso: &str) -> bool {
    if iso.ends_with('Z') {
        return true;
    }
    let time = iso.split_once('T').map_or(iso, |(_, time)| time);
    time.len() > 8 && (time[8..].contains('+') || time[8..].contains('-'))
}

/// Returns whether `val` is a `voyager_ogm.types.Duration` (or a subclass).
///
/// The imported class is authoritative, so a subclass is accepted while an
/// unrelated class that happens to be named `Duration` is not; the class name
/// is only a fallback for when the Python class cannot be imported.
fn duration_value_matches(val: &Bound<'_, PyAny>) -> PyResult<bool> {
    match values::duration_class(val.py()) {
        Ok(class) => val.is_instance(&class),
        Err(_) => Ok(val.get_type().name()? == "Duration"),
    }
}

/// Returns whether `val` is a `voyager_ogm.types.Point` (or a subclass).
///
/// The imported class is authoritative, so a subclass is accepted while an
/// unrelated class that happens to be named `Point` is not; the class name is
/// only a fallback for when the Python class cannot be imported.
fn point_value_matches(val: &Bound<'_, PyAny>) -> PyResult<bool> {
    match values::point_class(val.py()) {
        Ok(class) => val.is_instance(&class),
        Err(_) => Ok(val.get_type().name()? == "Point"),
    }
}

/// Formats a Python `datetime.timedelta` field triple with the same encoder the
/// native save/bulk/ingest path uses, so a typed literal binds exactly the text
/// Voyager writes for that value on a plain-string engine (FalkorDB, Apache AGE).
#[pyfunction]
fn format_timedelta_iso(days: i64, seconds: i64, microseconds: i64) -> String {
    voyager_drivers::value::format_iso_duration(
        0,
        days,
        seconds,
        microseconds.saturating_mul(1_000),
    )
}

/// Converts Python's typed temporal and spatial values into typed AST literals.
fn py_typed_literal(val: &Bound<'_, PyAny>) -> PyResult<Option<LiteralValue>> {
    if let Ok(_datetime) = val.cast::<PyDateTime>() {
        let iso: String = val.call_method0("isoformat")?.extract()?;
        let aware = iso_text_has_offset(&iso);
        return Ok(Some(if aware {
            LiteralValue::DateTime(iso)
        } else {
            LiteralValue::LocalDateTime(iso)
        }));
    }
    if let Ok(_date) = val.cast::<PyDate>() {
        let iso: String = val.call_method0("isoformat")?.extract()?;
        return Ok(Some(LiteralValue::Date(iso)));
    }
    if let Ok(_time) = val.cast::<PyTime>() {
        let iso: String = val.call_method0("isoformat")?.extract()?;
        let aware = iso_text_has_offset(&iso);
        return Ok(Some(if aware {
            LiteralValue::Time(iso)
        } else {
            LiteralValue::LocalTime(iso)
        }));
    }
    if let Ok(_delta) = val.cast::<PyDelta>() {
        let days: i64 = val.getattr("days")?.extract()?;
        let seconds: i64 = val.getattr("seconds")?.extract()?;
        let microseconds: i64 = val.getattr("microseconds")?.extract()?;
        // Share the driver's save/bulk encoder over the raw `timedelta` fields,
        // so a typed predicate binds exactly the text that Voyager wrote for
        // the same value on a plain-string engine (FalkorDB, Apache AGE).
        return Ok(Some(LiteralValue::Duration(format_timedelta_iso(
            days,
            seconds,
            microseconds,
        ))));
    }
    if duration_value_matches(val)? && val.hasattr("to_iso")? {
        let iso: String = val.call_method0("to_iso")?.extract()?;
        return Ok(Some(LiteralValue::Duration(iso)));
    }
    if point_value_matches(val)? && val.hasattr("srid")? && val.hasattr("x")? && val.hasattr("y")? {
        let srid: u32 = val.getattr("srid")?.extract()?;
        let x: f64 = val.getattr("x")?.extract()?;
        let y: f64 = val.getattr("y")?.extract()?;
        let z = val.getattr("z")?;
        return Ok(Some(if z.is_none() {
            LiteralValue::Point2D { srid, x, y }
        } else {
            LiteralValue::Point3D {
                srid,
                x,
                y,
                z: z.extract()?,
            }
        }));
    }
    Ok(None)
}

fn point_srid(srid: i64) -> PyResult<u32> {
    u32::try_from(srid).map_err(|_| {
        make_voyager_err(
            voyager_ogm::ErrorCode::InvalidClause,
            format!("Invalid point SRID {srid}: SRID must be a non-negative 32-bit integer"),
        )
    })
}

fn typed_expr(
    build: impl FnOnce(&mut QueryBuilder) -> voyager_ogm::Result<NodeHandle>,
) -> PyResult<PyAstExpr> {
    let mut builder = QueryBuilder::new();
    let handle = build(&mut builder).map_err(|error| match error {
        voyager_ogm::Error::InvalidClause(message) => {
            make_voyager_err(voyager_ogm::ErrorCode::InvalidClause, message)
        }
        other => make_voyager_err(voyager_ogm::ErrorCode::InvalidClause, other.to_string()),
    })?;
    Ok(PyAstExpr {
        arena: builder.into_arena(),
        handle,
    })
}

fn py_to_literal(val: &Bound<'_, PyAny>) -> PyResult<LiteralValue> {
    py_to_literal_depth(val, 0)
}

/// Converts a Python `LabelExpr.to_spec()` object into a typed label expression.
///
/// Fluent/PyO3 label errors are `INVALID_CLAUSE` without a JSON Pointer and name
/// the position (`node label` or `relationship type`); the Query Spec importer
/// keeps its `INVALID_SPEC` pointers for the same validation core.
fn py_to_label_expression(val: &Bound<'_, PyAny>, kind: &str) -> PyResult<LabelExpression> {
    let json = py_spec_to_json_value(val)?;
    voyager_ogm::spec::import::parse_fluent_label_expression(&json, kind).map_err(spec_error_to_py)
}

/// Extracts an optional property list of `(name, value)` tuples, validating
/// string names for lone surrogates while preserving PyO3's extraction order.
type PropertyPairs<'py> = Vec<(String, Bound<'py, PyAny>)>;

fn extract_optional_property_pairs<'py>(
    val: &Bound<'py, PyAny>,
) -> PyResult<Option<PropertyPairs<'py>>> {
    if val.is_none() {
        return Ok(None);
    }
    if let Ok(s) = val.cast::<PyString>() {
        py_string_to_rust(s, "Property name")?;
    }
    let items: Vec<Bound<'py, PyAny>> = val.extract()?;
    let mut pairs = Vec::with_capacity(items.len());
    for item in items {
        let (name, value): (Bound<'py, PyString>, Bound<'py, PyAny>) = item.extract()?;
        pairs.push((py_string_to_rust(&name, "Property name")?, value));
    }
    Ok(Some(pairs))
}

fn property_pairs_to_literals(
    pairs: Option<PropertyPairs<'_>>,
) -> PyResult<Vec<(String, LiteralValue)>> {
    let Some(pairs) = pairs else {
        return Ok(Vec::new());
    };
    let mut literals = Vec::with_capacity(pairs.len());
    for (name, value) in pairs {
        literals.push((name, py_to_literal(&value)?));
    }
    Ok(literals)
}

/// Converts the fluent label-expression property list into AST literal handles.
fn label_expr_property_handles(
    builder: &mut QueryBuilder,
    properties: Option<PropertyPairs<'_>>,
) -> PyResult<Vec<(String, NodeHandle)>> {
    let literals = property_pairs_to_literals(properties)?;
    Ok(literals
        .into_iter()
        .map(|(name, literal)| (name, builder.literal(literal)))
        .collect())
}

fn py_to_literal_depth(val: &Bound<'_, PyAny>, depth: usize) -> PyResult<LiteralValue> {
    if depth > MAX_AST_DEPTH {
        return Err(make_voyager_err(
            voyager_ogm::ErrorCode::RecursionDepthExceeded,
            format!(
                "Maximum literal recursion depth exceeded ({MAX_AST_DEPTH}). Input is too deeply nested or self-referencing."
            ),
        ));
    }
    if val.is_none() {
        Ok(LiteralValue::Null)
    } else if let Ok(b) = val.cast::<PyBool>() {
        Ok(LiteralValue::Bool(b.is_true()))
    } else if let Ok(i) = val.cast::<PyInt>() {
        Ok(LiteralValue::Int64(i.extract()?))
    } else if let Ok(f) = val.cast::<PyFloat>() {
        Ok(LiteralValue::Float64(f.value()))
    } else if let Ok(s) = val.cast::<PyString>() {
        Ok(LiteralValue::String(py_string_to_rust(
            s,
            "Literal string",
        )?))
    } else if let Ok(list) = val.cast::<PyList>() {
        let mut items = Vec::with_capacity(list.len());
        for item in list {
            items.push(py_to_literal_depth(&item, depth + 1)?);
        }
        Ok(LiteralValue::List(items))
    } else if let Ok(tuple) = val.cast::<PyTuple>() {
        let mut items = Vec::with_capacity(tuple.len());
        for item in tuple {
            items.push(py_to_literal_depth(&item, depth + 1)?);
        }
        Ok(LiteralValue::List(items))
    } else if let Ok(dict) = val.cast::<PyDict>() {
        let mut entries = Vec::with_capacity(dict.len());
        for (k, v) in dict {
            let key_str: String = if let Ok(s) = k.cast::<PyString>() {
                py_string_to_rust(s, "Literal key")?
            } else {
                k.extract()?
            };
            let val_lit = py_to_literal_depth(&v, depth + 1)?;
            entries.push((key_str, val_lit));
        }
        Ok(LiteralValue::Map(entries))
    } else if depth == 0
        && let Some(typed) = py_typed_literal(val)?
    {
        typed
            .validate()
            .map_err(|message| make_voyager_err(voyager_ogm::ErrorCode::InvalidClause, message))?;
        Ok(typed)
    } else if val.hasattr("isoformat")? {
        let iso: String = val.call_method0("isoformat")?.extract()?;
        Ok(LiteralValue::String(iso))
    } else if val.hasattr("hex")? && val.hasattr("urn")? {
        let s: String = val.str()?.extract()?;
        Ok(LiteralValue::String(s))
    } else if val.get_type().name()? == "Decimal" {
        if let Ok(f) = val
            .call_method0("__float__")
            .and_then(|v| v.extract::<f64>())
        {
            Ok(LiteralValue::Float64(f))
        } else {
            let s: String = val.str()?.extract()?;
            Ok(LiteralValue::String(s))
        }
    } else if depth == 0 {
        // A typed literal path names the offending Python type with a coded
        // error; a nested value keeps origin/main's plain ValueError.
        Err(make_voyager_err(
            voyager_ogm::ErrorCode::InvalidClause,
            format!("Unsupported parameter type: {}", python_type_name(val)),
        ))
    } else {
        Err(PyValueError::new_err(format!(
            "Unsupported parameter type: {}",
            json_type_name(val)
        )))
    }
}

/// Converts the right-hand side of a fluent `IN` / `NOT IN` comparison. A
/// Python list is the membership collection, so it is always a literal list;
/// anything else goes through the normal expression converter.
fn fluent_membership_operand(
    builder: &mut QueryBuilder,
    other: &Bound<'_, PyAny>,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    if other.cast::<PyList>().is_ok() {
        let lit = py_to_literal(other).map_err(|e| path_value_error(path, e.to_string()))?;
        return Ok(builder.literal(lit));
    }
    py_to_node_handle_depth(builder, other, 0, path)
}

fn property_list_to_literals(val: &Bound<'_, PyAny>) -> PyResult<Vec<(String, LiteralValue)>> {
    let list = val.cast::<PyList>().map_err(|_| {
        PyTypeError::new_err("relationship properties must be a list of (name, value) pairs")
    })?;
    let mut properties = Vec::with_capacity(list.len());
    for item in list {
        let (name, value): (String, Bound<'_, PyAny>) =
            match item.extract::<(Bound<'_, PyString>, Bound<'_, PyAny>)>() {
                Ok((name, value)) => (py_string_to_rust(&name, "Property name")?, value),
                Err(_) => item.extract::<(String, Bound<'_, PyAny>)>()?,
            };
        properties.push((name, py_to_literal(&value)?));
    }
    Ok(properties)
}

fn optional_property_list_to_literals(
    properties: Option<&Bound<'_, PyAny>>,
) -> PyResult<Vec<(String, LiteralValue)>> {
    match properties {
        Some(items) => property_pairs_to_literals(extract_optional_property_pairs(items)?),
        None => Ok(Vec::new()),
    }
}

fn parse_binary_op(s: &str) -> PyResult<BinaryOp> {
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
        other => Err(PyValueError::new_err(format!(
            "Unknown binary operator: '{other}'"
        ))),
    }
}

fn parse_aggregation_func(func: &str) -> PyResult<AggregationFunc> {
    match func.to_lowercase().as_str() {
        "count" => Ok(AggregationFunc::Count),
        "count_distinct" => Ok(AggregationFunc::CountDistinct),
        "sum" => Ok(AggregationFunc::Sum),
        "avg" => Ok(AggregationFunc::Avg),
        "min" => Ok(AggregationFunc::Min),
        "max" => Ok(AggregationFunc::Max),
        "collect" => Ok(AggregationFunc::Collect),
        "collect_distinct" => Ok(AggregationFunc::CollectDistinct),
        _ => Err(make_voyager_err(
            voyager_ogm::ErrorCode::InvalidClause,
            format!(
                "Unknown aggregation function: {func}. Expected one of: count, count_distinct, sum, avg, min, max, collect, collect_distinct."
            ),
        )),
    }
}

fn parse_unary_op(s: &str) -> PyResult<UnaryOp> {
    match s.to_ascii_lowercase().as_str() {
        "not" | "~" => Ok(UnaryOp::Not),
        "-" | "neg" => Ok(UnaryOp::Neg),
        "is_null" | "is null" => Ok(UnaryOp::IsNull),
        "is_not_null" | "is not null" => Ok(UnaryOp::IsNotNull),
        other => Err(PyValueError::new_err(format!(
            "Unknown unary operator: '{other}'"
        ))),
    }
}

/// Native AST Expression node handle wrapping a lightweight AST arena.
#[pyclass(name = "AstExpr", from_py_object)]
#[derive(Clone)]
pub struct PyAstExpr {
    pub(crate) arena: QueryAstArena,
    pub(crate) handle: NodeHandle,
}

#[pymethods]
impl PyAstExpr {
    /// Creates a property access expression for ``var.prop``.
    #[staticmethod]
    fn prop(
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
    ) -> Self {
        let mut b = QueryBuilder::new();
        let h = b.prop(var, prop);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    /// Creates an identifier expression for ``name``.
    #[staticmethod]
    fn ident(#[pyo3(from_py_with = extract_query_string)] name: String) -> Self {
        let mut b = QueryBuilder::new();
        let h = b.ident(name);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    /// Creates a label predicate for ``variable`` with the given ``labels``.
    #[staticmethod]
    fn label(
        #[pyo3(from_py_with = extract_query_string)] variable: String,
        #[pyo3(from_py_with = extract_query_string_list)] labels: Vec<String>,
    ) -> Self {
        let mut b = QueryBuilder::new();
        let h = b.label_predicate(variable, labels);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    /// Creates a literal expression from a Python value.
    #[staticmethod]
    fn literal(val: &Bound<'_, PyAny>) -> PyResult<Self> {
        let lit = py_to_literal(val)?;
        let mut b = QueryBuilder::new();
        let h = b.literal(lit);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds an explicit map literal from a sequence of (key, value) pairs.
    #[staticmethod]
    fn map_literal(entries: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = entries.py();
        let sequence = PyTuple::new(py, [PyString::new(py, "map").into_any(), entries.clone()])?;
        let mut builder = QueryBuilder::new();
        let handle =
            py_to_node_handle_depth(&mut builder, sequence.as_any(), 0, &SpecPath::fluent())?;
        Ok(Self {
            arena: builder.into_arena(),
            handle,
        })
    }

    /// Builds a map projection from a target expression and element descriptors.
    #[staticmethod]
    fn map_projection(target: &Bound<'_, PyAny>, elements: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = elements.py();
        let sequence = PyTuple::new(
            py,
            [
                PyString::new(py, "map_proj").into_any(),
                target.clone(),
                elements.clone(),
            ],
        )?;
        let mut builder = QueryBuilder::new();
        let handle =
            py_to_node_handle_depth(&mut builder, sequence.as_any(), 0, &SpecPath::fluent())?;
        Ok(Self {
            arena: builder.into_arena(),
            handle,
        })
    }

    /// Creates a date literal expression from an ISO-8601 date string.
    #[staticmethod]
    fn lit_date(#[pyo3(from_py_with = extract_query_string)] value: String) -> PyResult<Self> {
        typed_expr(|builder| builder.lit_date(value))
    }

    /// Creates a zoned datetime literal expression from an ISO-8601 string.
    #[staticmethod]
    fn lit_datetime(#[pyo3(from_py_with = extract_query_string)] value: String) -> PyResult<Self> {
        typed_expr(|builder| builder.lit_datetime(value))
    }

    /// Creates a local datetime literal expression from an ISO-8601 string.
    #[staticmethod]
    fn lit_localdatetime(
        #[pyo3(from_py_with = extract_query_string)] value: String,
    ) -> PyResult<Self> {
        typed_expr(|builder| builder.lit_localdatetime(value))
    }

    /// Creates a zoned time literal expression from an ISO-8601 string.
    #[staticmethod]
    fn lit_time(#[pyo3(from_py_with = extract_query_string)] value: String) -> PyResult<Self> {
        typed_expr(|builder| builder.lit_time(value))
    }

    /// Creates a local time literal expression from an ISO-8601 string.
    #[staticmethod]
    fn lit_localtime(#[pyo3(from_py_with = extract_query_string)] value: String) -> PyResult<Self> {
        typed_expr(|builder| builder.lit_localtime(value))
    }

    /// Creates a duration literal expression from an ISO-8601 duration string.
    #[staticmethod]
    fn lit_duration(#[pyo3(from_py_with = extract_query_string)] value: String) -> PyResult<Self> {
        typed_expr(|builder| builder.lit_duration(value))
    }

    /// Creates a 2D point literal expression with the given SRID and coordinates.
    #[staticmethod]
    fn lit_point_2d(srid: i64, x: f64, y: f64) -> PyResult<Self> {
        let srid = point_srid(srid)?;
        typed_expr(|builder| builder.lit_point_2d(srid, x, y))
    }

    /// Creates a 3D point literal expression with the given SRID and coordinates.
    #[staticmethod]
    fn lit_point_3d(srid: i64, x: f64, y: f64, z: f64) -> PyResult<Self> {
        let srid = point_srid(srid)?;
        typed_expr(|builder| builder.lit_point_3d(srid, x, y, z))
    }

    /// Creates a binary operation expression from ``left``, operator ``op``, and ``right``.
    #[staticmethod]
    fn binary(
        left: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_string)] op: String,
        right: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let op_parsed = parse_binary_op(&op)?;
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, left, 0, &SpecPath::fluent())?;
        let right_h = py_to_node_handle_depth(&mut b, right, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, op_parsed, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Creates a unary operation expression from operator ``op`` and ``operand``.
    #[staticmethod]
    fn unary(
        #[pyo3(from_py_with = extract_query_string)] op: String,
        operand: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let op_parsed = parse_unary_op(&op)?;
        let mut b = QueryBuilder::new();
        let op_h = py_to_node_handle_depth(&mut b, operand, 0, &SpecPath::fluent())?;
        let h = b.unary_expr(op_parsed, op_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Creates a function call expression for ``name`` with the given arguments.
    #[staticmethod]
    fn function(
        #[pyo3(from_py_with = extract_query_string)] name: String,
        args: Vec<Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let mut arg_handles = Vec::with_capacity(args.len());
        for arg in &args {
            arg_handles.push(py_to_node_handle_depth(
                &mut b,
                arg,
                0,
                &SpecPath::fluent(),
            )?);
        }
        let h = b.function(name, arg_handles);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds an ``IN`` membership predicate against ``other``.
    fn in_(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = fluent_membership_operand(&mut b, other, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::In, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds a ``NOT IN`` membership predicate against ``other``.
    fn not_in(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = fluent_membership_operand(&mut b, other, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::NotIn, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds a ``CONTAINS`` string predicate against ``other``.
    fn contains(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Contains, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds a ``STARTS WITH`` string predicate against ``other``.
    fn startswith(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::StartsWith, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds an ``ENDS WITH`` string predicate against ``other``.
    fn endswith(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::EndsWith, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    /// Builds an ``IS NULL`` unary predicate.
    fn is_null(&self) -> Self {
        let mut b = QueryBuilder::new();
        let op_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.unary_expr(UnaryOp::IsNull, op_h);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    /// Builds an ``IS NOT NULL`` unary predicate.
    fn is_not_null(&self) -> Self {
        let mut b = QueryBuilder::new();
        let op_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.unary_expr(UnaryOp::IsNotNull, op_h);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    fn __add__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Add, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __radd__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Add, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __sub__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Sub, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __rsub__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Sub, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __mul__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Mul, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __rmul__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Mul, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __truediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Div, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __rtruediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Div, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __mod__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Mod, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __rmod__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Mod, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __neg__(&self) -> Self {
        let mut b = QueryBuilder::new();
        let op_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.unary_expr(UnaryOp::Neg, op_h);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    fn __and__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::And, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __rand__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::And, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __or__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Or, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __ror__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Or, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __xor__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, BinaryOp::Xor, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __rxor__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut b = QueryBuilder::new();
        let left_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let right_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.binary_expr(left_h, BinaryOp::Xor, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __invert__(&self) -> Self {
        let mut b = QueryBuilder::new();
        let op_h = b.import_subarena(self.arena.clone(), self.handle);
        let h = b.unary_expr(UnaryOp::Not, op_h);
        Self {
            arena: b.into_arena(),
            handle: h,
        }
    }

    fn __bool__(&self) -> PyResult<bool> {
        Err(PyTypeError::new_err(
            "Evaluating a Voyager AstExpr in a boolean context is not supported.",
        ))
    }

    fn __richcmp__(
        &self,
        other: &Bound<'_, PyAny>,
        op: pyo3::pyclass::CompareOp,
    ) -> PyResult<Self> {
        let bin_op = match op {
            pyo3::pyclass::CompareOp::Eq => BinaryOp::Eq,
            pyo3::pyclass::CompareOp::Ne => BinaryOp::Neq,
            pyo3::pyclass::CompareOp::Lt => BinaryOp::Lt,
            pyo3::pyclass::CompareOp::Le => BinaryOp::Lte,
            pyo3::pyclass::CompareOp::Gt => BinaryOp::Gt,
            pyo3::pyclass::CompareOp::Ge => BinaryOp::Gte,
        };
        let mut b = QueryBuilder::new();
        let left_h = b.import_subarena(self.arena.clone(), self.handle);
        let right_h = py_to_node_handle_depth(&mut b, other, 0, &SpecPath::fluent())?;
        let h = b.binary_expr(left_h, bin_op, right_h);
        Ok(Self {
            arena: b.into_arena(),
            handle: h,
        })
    }

    fn __repr__(&self) -> String {
        format!("<AstExpr handle={:?}>", self.handle)
    }
}

/// Maximum recursion depth allowed when converting Python expression trees to AST node handles.
pub(crate) const MAX_AST_DEPTH: usize = 256;

/// Maximum recursion depth allowed when converting a Python Query Spec dictionary to JSON.
const MAX_SPEC_JSON_DEPTH: usize = 512;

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
    )
}

fn py_to_node_handle(builder: &mut QueryBuilder, val: &Bound<'_, PyAny>) -> PyResult<NodeHandle> {
    py_to_node_handle_depth(builder, val, 0, &SpecPath::fluent())
}

#[inline(never)]
fn try_import_native_ast(builder: &mut QueryBuilder, val: &Bound<'_, PyAny>) -> Option<NodeHandle> {
    if let Ok(py_expr) = val.cast::<PyAstExpr>() {
        let borrowed = py_expr.borrow();
        return Some(builder.import_subarena(borrowed.arena.clone(), borrowed.handle));
    }
    if let Ok(native_attr) = val.getattr("_native_expr")
        && let Ok(py_expr) = native_attr.cast::<PyAstExpr>()
    {
        let borrowed = py_expr.borrow();
        return Some(builder.import_subarena(borrowed.arena.clone(), borrowed.handle));
    }
    None
}

#[inline(never)]
fn handle_dict_expr(
    builder: &mut QueryBuilder,
    dict: &Bound<'_, PyDict>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    if let Some(ver_item) = dict.get_item("spec_version")? {
        let ver_path = path.key("spec_version");
        let ver: u32 = extract_required(&ver_item, &ver_path, "an integer major version")?;
        if ver != voyager_ogm::spec::SPEC_VERSION {
            return Err(make_voyager_err(
                voyager_ogm::ErrorCode::InvalidSpec,
                format!(
                    "Unsupported expression spec_version: {ver}. Supported major versions: {}.",
                    voyager_ogm::spec::SPEC_VERSION
                ),
            ));
        }
    }
    if let Some(rev_item) = dict.get_item("spec_revision")?
        && !rev_item.is_none()
    {
        let rev_path = path.key("spec_revision");
        let rev: u32 = extract_required(&rev_item, &rev_path, "an integer spec revision")?;
        if rev < 1 {
            return Err(path_error(
                &rev_path,
                format!("Invalid expression spec_revision: {rev}. The minimum revision is 1."),
            ));
        }
        if rev > voyager_ogm::spec::SPEC_REVISION {
            return Err(path_error(
                &rev_path,
                format!(
                    "The expression requires Query Spec revision {rev}; this Voyager supports up to revision {}.",
                    voyager_ogm::spec::SPEC_REVISION
                ),
            ));
        }
    }
    if let Some(inner_expr) = dict.get_item("expr")? {
        return py_to_node_handle_depth(builder, &inner_expr, depth + 1, &path.key("expr"));
    }
    // A dict without an `expr` key is a nested query spec in the fluent API.
    // Convert it to JSON and build it through the Rust consumer so the parsing
    // logic exists in one place. A dict that is not a valid spec keeps that
    // meaning, and the error names map_(...) so a caller who meant a map value
    // has an explicit spelling.
    let nested = py_spec_to_json_value(dict.as_any())?;
    let nested_builder = voyager_ogm::spec::build_nested_query(&nested).map_err(|error| {
        let message = format!(
            "{} If you meant a Cypher map value, wrap it with map_(...): a plain dict in an expression position is a nested Query Spec document.",
            error.message()
        );
        spec_error_to_py(voyager_ogm::spec::SpecError::new(
            error.code(),
            error.path().map(str::to_string),
            message,
        ))
    })?;
    let (nested_arena, nested_handle) = nested_builder.build();
    Ok(builder.import_subarena(nested_arena, nested_handle))
}

/// Reads a Query Spec v1 array position as a sequence of items, accepting both
/// spellings the protocol allows: a Python `list` (the JSON array form, e.g.
/// after `json.loads`/`json.dumps`) and a Python `tuple` (the form the Python
/// SDK emits). The two are interchangeable, so every array position goes
/// through here instead of ad-hoc `PyTuple`/`PyList` casts.
fn as_spec_sequence<'a>(val: &Bound<'a, PyAny>) -> Option<Bound<'a, PyTuple>> {
    if let Ok(tuple) = val.cast::<PyTuple>() {
        Some(tuple.clone())
    } else if let Ok(list) = val.cast::<PyList>() {
        Some(list.to_tuple())
    } else {
        None
    }
}

/// Reads a spec array position whose shape is part of the v1 contract. A
/// non-sequence value fails with `INVALID_SPEC` at `path` (or `INVALID_CLAUSE`
/// for a fluent caller) instead of a bare PyO3 `TypeError`.
fn expect_spec_array<'a>(
    val: &Bound<'a, PyAny>,
    path: &SpecPath,
    field: &str,
) -> PyResult<Bound<'a, PyTuple>> {
    as_spec_sequence(val).ok_or_else(|| {
        path_error(
            path,
            format!(
                "Invalid '{field}': expected a JSON array (list or tuple), got {}.",
                json_type_name(val)
            ),
        )
    })
}

/// Validates the item count of a fixed-arity spec array so a too-short
/// sequence fails with a clear, field-named error instead of the bare
/// `IndexError` a later `get_item` would raise.
fn check_spec_arity(
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
    field: &str,
    min_items: usize,
    shape: &str,
) -> PyResult<()> {
    let len = tuple.len();
    if len < min_items {
        return Err(path_error(
            path,
            format!("Invalid '{field}': expected at least {min_items} item(s) {shape}, got {len}."),
        ));
    }
    Ok(())
}

/// Validates the item count of a fixed-arity spec array against both bounds.
///
/// Every fixed shape in the v1 schema carries `maxItems`; an item past the
/// documented shape is a spec error at the extra item's own path instead of
/// being read and silently dropped. Path steps use the narrower
/// [`reject_extra_step_items`] tolerance, which still accepts trailing `null`
/// placeholders.
fn check_spec_arity_bounded(
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
    field: &str,
    min_items: usize,
    max_items: usize,
    shape: &str,
) -> PyResult<()> {
    check_spec_arity(tuple, path, field, min_items, shape)?;
    if tuple.len() > max_items {
        let extra = tuple.get_item(max_items)?;
        return Err(path_error(
            &path.index(max_items),
            format!(
                "Invalid '{field}': unexpected {} after the documented shape {shape}. This position accepts at most {max_items} item(s).",
                json_type_name(&extra)
            ),
        ));
    }
    Ok(())
}

/// Strips one leading `$` from a parameter name, matching the Python SDK's
/// `param()` helper (`param("$batch")` and `param("batch")` are the same
/// parameter). Exactly one `$` is removed; `"$$x"` still names `"$x"`.
fn strip_leading_dollar(name: String) -> String {
    match name.strip_prefix('$') {
        Some(stripped) => stripped.to_string(),
        None => name,
    }
}

/// Rejects items past a path step's documented shape unless they are `null`.
///
/// A node step documents `[node, variable, labels, properties]` and an edge
/// step documents `[edge, direction, types, variable, min_hops, max_hops,
/// properties]`. Trailing `null` placeholders stay accepted; any other extra
/// item is a spec error rather than being dropped.
fn reject_extra_step_items(
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
    field: &str,
    documented_items: usize,
    shape: &str,
) -> PyResult<()> {
    for idx in documented_items..tuple.len() {
        let item = tuple.get_item(idx)?;
        if !item.is_none() {
            return Err(path_error(
                &path.index(idx),
                format!(
                    "Invalid {field}: unexpected {} after the documented shape {shape}. This path step accepts no further items.",
                    json_type_name(&item)
                ),
            ));
        }
    }
    Ok(())
}

/// Parses a path step's optional properties item into `property -> expression`
/// pairs.
///
/// Omitted and `null` both mean "no properties"; an empty object is treated the
/// same way. A non-object is rejected at the properties item's path, and each
/// value is parsed with the strict tagged-expression rule, so a bare scalar
/// fails at `/.../properties/<name>` with the `["lit", value]` hint.
fn parse_step_properties(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    idx: usize,
    depth: usize,
    step_path: &SpecPath,
    field: &str,
) -> PyResult<Vec<(String, NodeHandle)>> {
    let Some(item) = optional_step_item(tuple, idx)? else {
        return Ok(Vec::new());
    };
    if item.is_none() {
        return Ok(Vec::new());
    }
    let properties_path = step_path.index(idx);
    let dict = item.cast::<PyDict>().map_err(|_| {
        path_error(
            &properties_path,
            format!(
                "Invalid {field} properties: expected a JSON object mapping property names to expressions, or null, got {}.",
                json_type_name(&item)
            ),
        )
    })?;
    let mut properties = Vec::with_capacity(dict.len());
    for (key, value) in dict.iter() {
        let name: String = if let Ok(s) = key.cast::<PyString>() {
            py_string_to_rust(s, "Path step property name")?
        } else {
            return Err(path_error(
                &properties_path,
                format!(
                    "Invalid {field} properties: property names must be strings, got {}.",
                    json_type_name(&key)
                ),
            ));
        };
        let value_path = properties_path.key(&name);
        let value_handle = py_to_node_handle_depth(builder, &value, depth, &value_path)?;
        properties.push((name, value_handle));
    }
    Ok(properties)
}

/// Returns item `idx` of a path step, or `None` when the step is shorter.
fn optional_step_item<'py>(
    tuple: &Bound<'py, PyTuple>,
    idx: usize,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if idx < tuple.len() {
        Ok(Some(tuple.get_item(idx)?))
    } else {
        Ok(None)
    }
}

#[inline(never)]
fn handle_prop_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'prop'",
        3,
        3,
        "[prop, variable, property]",
    )?;
    let var: String =
        extract_required_string(&tuple.get_item(1)?, &path.index(1), "a string variable")?;
    if var.is_empty() {
        return Err(path_error(
            &path.index(1),
            "Invalid 'prop': the variable must be a non-empty string.",
        ));
    }
    let prop: String =
        extract_required_string(&tuple.get_item(2)?, &path.index(2), "a string property")?;
    Ok(builder.prop(var, prop))
}

#[inline(never)]
fn handle_ident_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(tuple, path, "expression 'ident'", 2, 2, "[ident, name]")?;
    let name: String =
        extract_required_string(&tuple.get_item(1)?, &path.index(1), "a string name")?;
    if name.is_empty() {
        return Err(path_error(
            &path.index(1),
            "Invalid 'ident': the identifier must be a non-empty string.",
        ));
    }
    Ok(builder.ident(name))
}

#[inline(never)]
fn handle_param_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(tuple, path, "expression 'param'", 2, 2, "[param, name]")?;
    let name: String =
        extract_required_string(&tuple.get_item(1)?, &path.index(1), "a string name")?;
    let name = strip_leading_dollar(name);
    if name.is_empty() {
        return Err(path_error(
            &path.index(1),
            "Invalid 'param': the parameter name must be a non-empty string.",
        ));
    }
    Ok(builder.param(name))
}

#[inline(never)]
fn handle_lit_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(tuple, path, "expression 'lit'", 2, 2, "[lit, value]")?;
    let value_path = path.index(1);
    let raw = tuple.get_item(1)?;
    let lit = py_to_literal(&raw).map_err(|error| {
        // A coded typed-literal error names the Python type; keep it instead of
        // wrapping it back into origin/main's plain ValueError.
        if error.is_instance_of::<VoyagerError>(raw.py()) {
            error
        } else {
            path_value_error(&value_path, error.to_string())
        }
    })?;
    Ok(builder.literal(lit))
}

fn typed_literal_message(error: voyager_ogm::Error) -> String {
    match error {
        voyager_ogm::Error::InvalidClause(message) | voyager_ogm::Error::InvalidSpec(message) => {
            message
        }
        other => other.to_string(),
    }
}

#[inline(never)]
fn handle_lit_temporal_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
    kind: &str,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        &format!("expression '{kind}'"),
        2,
        2,
        &format!("[{kind}, iso8601]"),
    )?;
    let value_path = path.index(1);
    let value: String =
        extract_required_string(&tuple.get_item(1)?, &value_path, "an ISO-8601 string")?;
    let result = match kind {
        "lit_date" => builder.lit_date(value),
        "lit_datetime" => builder.lit_datetime(value),
        "lit_localdatetime" => builder.lit_localdatetime(value),
        "lit_time" => builder.lit_time(value),
        "lit_localtime" => builder.lit_localtime(value),
        "lit_duration" => builder.lit_duration(value),
        _ => {
            return Err(typed_literal_path_error(
                path,
                format!("Unknown typed literal tag '{kind}'."),
            ));
        }
    };
    result.map_err(|error| typed_literal_path_error(&value_path, typed_literal_message(error)))
}

#[inline(never)]
fn handle_lit_point_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'lit_point'",
        2,
        2,
        "[lit_point, [srid, x, y(, z)]]",
    )?;
    let coords_path = path.index(1);
    let coords = expect_spec_array(&tuple.get_item(1)?, &coords_path, "lit_point coordinates")?;
    if coords.len() != 3 && coords.len() != 4 {
        return Err(typed_literal_path_error(
            &coords_path,
            format!(
                "Invalid 'lit_point': expected [srid, x, y] or [srid, x, y, z], got {} items.",
                coords.len()
            ),
        ));
    }
    let srid_path = coords_path.index(0);
    let srid: i64 = extract_required(
        &coords.get_item(0)?,
        &srid_path,
        "a non-negative integer SRID",
    )?;
    let srid = point_srid(srid)?;
    let x: f64 = extract_required(&coords.get_item(1)?, &coords_path.index(1), "a finite x")?;
    let y: f64 = extract_required(&coords.get_item(2)?, &coords_path.index(2), "a finite y")?;
    let result = if coords.len() == 3 {
        builder.lit_point_2d(srid, x, y)
    } else {
        let z: f64 = extract_required(&coords.get_item(3)?, &coords_path.index(3), "a finite z")?;
        builder.lit_point_3d(srid, x, y, z)
    };
    result.map_err(|error| typed_literal_path_error(&coords_path, typed_literal_message(error)))
}

#[inline(never)]
fn handle_fn_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(tuple, path, "expression 'fn'", 3, 3, "[fn, name, args]")?;
    let name: String =
        extract_required_string(&tuple.get_item(1)?, &path.index(1), "a string name")?;
    let args_path = path.index(2);
    let args_seq = expect_spec_array(&tuple.get_item(2)?, &args_path, "fn args")?;
    let mut arg_handles = Vec::with_capacity(args_seq.len());
    for (idx, arg) in args_seq.iter().enumerate() {
        arg_handles.push(py_to_node_handle_depth(
            builder,
            &arg,
            depth + 1,
            &args_path.index(idx),
        )?);
    }
    Ok(builder.function(name, arg_handles))
}

#[inline(never)]
fn handle_case_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'case'",
        4,
        4,
        "[case, operand, branches, else_branch]",
    )?;
    let op_item = tuple.get_item(1)?;
    let operand = if op_item.is_none() {
        None
    } else {
        Some(py_to_node_handle_depth(
            builder,
            &op_item,
            depth + 1,
            &path.index(1),
        )?)
    };
    let branches_path = path.index(2);
    let branches_seq = expect_spec_array(&tuple.get_item(2)?, &branches_path, "case branches")?;
    let mut branches = Vec::with_capacity(branches_seq.len());
    for (idx, item) in branches_seq.iter().enumerate() {
        let branch_path = branches_path.index(idx);
        let branch = expect_spec_array(&item, &branch_path, "case branch")?;
        check_spec_arity_bounded(&branch, &branch_path, "case branch", 2, 2, "[when, then]")?;
        let w = py_to_node_handle_depth(
            builder,
            &branch.get_item(0)?,
            depth + 1,
            &branch_path.index(0),
        )?;
        let t = py_to_node_handle_depth(
            builder,
            &branch.get_item(1)?,
            depth + 1,
            &branch_path.index(1),
        )?;
        branches.push((w, t));
    }
    let else_item = tuple.get_item(3)?;
    let else_branch = if else_item.is_none() {
        None
    } else {
        Some(py_to_node_handle_depth(
            builder,
            &else_item,
            depth + 1,
            &path.index(3),
        )?)
    };
    Ok(builder.case_when(operand, branches, else_branch))
}

#[inline(never)]
fn handle_list_comp_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'list_comp'",
        5,
        5,
        "[list_comp, variable, list_expr, where_filter, map_expr]",
    )?;
    let var: String =
        extract_required_string(&tuple.get_item(1)?, &path.index(1), "a string variable")?;
    let list_h = py_to_node_handle_depth(builder, &tuple.get_item(2)?, depth + 1, &path.index(2))?;
    let wh_item = tuple.get_item(3)?;
    let where_filter = if wh_item.is_none() {
        None
    } else {
        Some(py_to_node_handle_depth(
            builder,
            &wh_item,
            depth + 1,
            &path.index(3),
        )?)
    };
    let map_item = tuple.get_item(4)?;
    let map_expr = if map_item.is_none() {
        None
    } else {
        Some(py_to_node_handle_depth(
            builder,
            &map_item,
            depth + 1,
            &path.index(4),
        )?)
    };
    Ok(builder.list_comprehension(var, list_h, where_filter, map_expr))
}

#[inline(never)]
fn handle_pattern_comp_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'pattern_comp'",
        4,
        4,
        "[pattern_comp, path_spec, where_filter, proj_expr]",
    )?;
    let path_spec = tuple.get_item(1)?;
    let path_h = build_path_from_py(builder, &path_spec, depth + 1, &path.index(1))?;
    let wh_item = tuple.get_item(2)?;
    let where_filter = if wh_item.is_none() {
        None
    } else {
        Some(py_to_node_handle_depth(
            builder,
            &wh_item,
            depth + 1,
            &path.index(2),
        )?)
    };
    let proj_h = py_to_node_handle_depth(builder, &tuple.get_item(3)?, depth + 1, &path.index(3))?;
    Ok(builder.pattern_comprehension(path_h, where_filter, proj_h))
}

#[inline(never)]
fn handle_exists_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'exists'",
        2,
        2,
        "[exists, subquery_spec]",
    )?;
    let sub_spec = tuple.get_item(1)?;
    let sub_h = build_subquery_from_py(builder, &sub_spec, depth + 1, &path.index(1))?;
    Ok(builder.exists_subquery(sub_h))
}

#[inline(never)]
fn handle_count_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'count'",
        2,
        2,
        "[count, subquery_spec]",
    )?;
    let sub_spec = tuple.get_item(1)?;
    let sub_h = build_subquery_from_py(builder, &sub_spec, depth + 1, &path.index(1))?;
    Ok(builder.count_subquery(sub_h))
}

#[inline(never)]
fn handle_collect_subquery_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'collect_subquery'",
        2,
        2,
        "[collect_subquery, query_spec]",
    )?;
    let sub = build_subquery_from_py(builder, &tuple.get_item(1)?, depth + 1, &path.index(1))?;
    Ok(builder.collect_subquery_handle(sub))
}

#[inline(never)]
fn handle_list_literal_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(tuple, path, "expression 'list'", 2, 2, "[list, items]")?;
    let items_path = path.index(1);
    let items_seq = expect_spec_array(&tuple.get_item(1)?, &items_path, "list items")?;
    let mut item_handles = Vec::with_capacity(items_seq.len());
    for (idx, item) in items_seq.iter().enumerate() {
        item_handles.push(py_to_node_handle_depth(
            builder,
            &item,
            depth + 1,
            &items_path.index(idx),
        )?);
    }
    Ok(builder.list_literal(item_handles))
}

fn validate_py_map_key(kind: &str, key: &str, path: &SpecPath) -> PyResult<()> {
    voyager_ogm::emitters::validate_map_key(kind, key)
        .map_err(|error| path_error(path, error.to_string()))
}

#[inline(never)]
fn handle_map_literal_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(tuple, path, "expression 'map'", 2, 2, "[map, entries]")?;
    let entries_path = path.index(1);
    let entries = expect_spec_array(&tuple.get_item(1)?, &entries_path, "map entries")?;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut parsed = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = entries_path.index(index);
        let pair = expect_spec_array(&entry, &entry_path, "map entry")?;
        check_spec_arity_bounded(&pair, &entry_path, "map entry", 2, 2, "[key, expression]")?;
        let key_path = entry_path.index(0);
        let key: String =
            extract_required_string(&pair.get_item(0)?, &key_path, "a string map key")?;
        validate_py_map_key("map key", &key, &key_path)?;
        if !seen.insert(key.clone()) {
            return Err(path_error(
                &key_path,
                format!(
                    "Invalid map literal: duplicate key {key:?}; every key in a map literal must be unique"
                ),
            ));
        }
        let value =
            py_to_node_handle_depth(builder, &pair.get_item(1)?, depth + 1, &entry_path.index(1))?;
        parsed.push((key, value));
    }
    Ok(builder.map_literal(parsed))
}

#[inline(never)]
fn handle_map_projection_tuple(
    builder: &mut QueryBuilder,
    tuple: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    check_spec_arity_bounded(
        tuple,
        path,
        "expression 'map_proj'",
        3,
        3,
        "[map_proj, target, elements]",
    )?;
    let target = py_to_node_handle_depth(builder, &tuple.get_item(1)?, depth + 1, &path.index(1))?;
    if !matches!(
        builder.arena().get(target),
        Ok(voyager_ogm::AstNode::Identifier(_))
    ) {
        return Err(path_error(
            &path.index(1),
            "Invalid map projection target: a map projection must target a bound variable (a node, a relationship, or a WITH/UNWIND-bound value); use [\"ident\", name] instead of a property, literal or other expression",
        ));
    }
    let elements_path = path.index(2);
    let elements = expect_spec_array(
        &tuple.get_item(2)?,
        &elements_path,
        "map projection elements",
    )?;
    if elements.is_empty() {
        return Err(path_error(
            &elements_path,
            "Invalid map projection: at least one selector or entry is required",
        ));
    }
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut all_properties = 0usize;
    let mut parsed = Vec::with_capacity(elements.len());
    for (index, element) in elements.iter().enumerate() {
        let element_path = elements_path.index(index);
        let sequence = expect_spec_array(&element, &element_path, "map projection element")?;
        if sequence.is_empty() {
            return Err(path_error(
                &element_path,
                "Invalid map projection element: expected [prop, name], [entry, key, expression] or [all]",
            ));
        }
        let tag: String = extract_required_string(
            &sequence.get_item(0)?,
            &element_path.index(0),
            "a string element tag",
        )?;
        match tag.as_str() {
            "prop" => {
                check_spec_arity_bounded(
                    &sequence,
                    &element_path,
                    "map projection element 'prop'",
                    2,
                    2,
                    "[prop, name]",
                )?;
                let name_path = element_path.index(1);
                let name: String = extract_required_string(
                    &sequence.get_item(1)?,
                    &name_path,
                    "a string property name",
                )?;
                validate_py_map_key("map projection property", &name, &name_path)?;
                if !seen.insert(name.clone()) {
                    return Err(path_error(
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
                    &sequence,
                    &element_path,
                    "map projection element 'entry'",
                    3,
                    3,
                    "[entry, key, expression]",
                )?;
                let key_path = element_path.index(1);
                let key: String = extract_required_string(
                    &sequence.get_item(1)?,
                    &key_path,
                    "a string entry key",
                )?;
                validate_py_map_key("map projection key", &key, &key_path)?;
                if !seen.insert(key.clone()) {
                    return Err(path_error(
                        &key_path,
                        format!(
                            "Invalid map projection: duplicate output key {key:?}; each property and entry key may appear at most once"
                        ),
                    ));
                }
                let expression = py_to_node_handle_depth(
                    builder,
                    &sequence.get_item(2)?,
                    depth + 1,
                    &element_path.index(2),
                )?;
                parsed.push(MapProjectionElement::Entry { key, expression });
            }
            "all" => {
                check_spec_arity_bounded(
                    &sequence,
                    &element_path,
                    "map projection element 'all'",
                    1,
                    1,
                    "[all]",
                )?;
                all_properties += 1;
                if all_properties > 1 {
                    return Err(path_error(
                        &element_path,
                        "Invalid map projection: the `.*` selector may appear at most once",
                    ));
                }
                parsed.push(MapProjectionElement::AllProperties);
            }
            other => {
                return Err(path_error(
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

#[inline(never)]
fn handle_literal_fallback(
    builder: &mut QueryBuilder,
    val: &Bound<'_, PyAny>,
    depth: usize,
    _path: &SpecPath,
) -> PyResult<NodeHandle> {
    match py_to_literal_depth(val, depth) {
        Ok(lit) => Ok(builder.literal(lit)),
        Err(err) if err.is_instance_of::<VoyagerError>(val.py()) => Err(err),
        Err(_) => {
            let msg = format!(
                "Cannot convert Python object to AST node handle: {}",
                json_type_name(val)
            );
            Err(make_voyager_err(voyager_ogm::ErrorCode::InvalidSpec, msg))
        }
    }
}

fn py_to_node_handle_depth(
    builder: &mut QueryBuilder,
    val: &Bound<'_, PyAny>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    if depth > MAX_AST_DEPTH {
        return Err(path_value_error(
            path,
            format!(
                "Maximum AST expression recursion depth exceeded ({MAX_AST_DEPTH}). Query is too deeply nested.",
            ),
        ));
    }
    // Direct Native AST Expression fast-path:
    if let Some(h) = try_import_native_ast(builder, val) {
        return Ok(h);
    }
    if let Ok(dict) = val.cast::<PyDict>() {
        return handle_dict_expr(builder, dict, depth, path);
    }
    // In an expression position a sequence is always a tagged expression: there
    // is no implicit literal-list spelling. Lists and tuples are accepted
    // interchangeably, but the first item must be a known expression tag.
    if let Some(tuple) = as_spec_sequence(val) {
        return handle_expr_sequence(builder, tuple, depth, path);
    }
    handle_literal_fallback(builder, val, depth, path)
}

/// Suggestion appended to expression-array errors, naming the two explicit
/// spellings for a list value.
const EXPRESSION_ARRAY_HINT: &str =
    "Use [\"lit\", [...]] for a literal list or [\"list\", [...]] for a list of expressions.";

/// Validates the first item of an expression sequence and returns its tag.
///
/// A JSON array in an expression position is never a literal list: it must be a
/// tagged expression descriptor, so the first item must be a known expression
/// tag. Empty sequences, non-string first items and unknown tags are rejected at
/// the sequence's own JSON Pointer.
fn expression_tag(tuple: &Bound<'_, PyTuple>, path: &SpecPath) -> PyResult<String> {
    if tuple.is_empty() {
        return Err(path_error(
            path,
            format!(
                "Empty expression array: an expression array must start with a known expression tag. {}",
                EXPRESSION_ARRAY_HINT
            ),
        ));
    }
    let first = tuple.get_item(0)?;
    let tag = if let Ok(s) = first.cast::<PyString>() {
        py_string_to_rust(s, "Expression tag")?
    } else {
        let type_name = json_type_name(&first);
        let rendered = match render_json_scalar(&first) {
            Some(value) => format!("got {value} ({type_name})"),
            None => format!("got {type_name}"),
        };
        return Err(path_error(
            path,
            format!(
                "Invalid expression array: the first element must be a known expression tag string, {rendered}. {}",
                EXPRESSION_ARRAY_HINT
            ),
        ));
    };
    if tag == "agg" {
        return Err(path_error(
            path,
            "Invalid expression 'agg': aggregations are only valid as projection items in 'projections' or 'with_clauses[i].projections', not in where, order_by, set, function arguments or other expression positions. Write the aggregate as [\"agg\", variable, property, func, alias] or [\"agg\", expression, func, alias] in a projection list instead.",
        ));
    }
    if !is_known_expr_tag(&tag) {
        return Err(path_error(
            path,
            format!(
                "Unknown expression tag '{tag}': the first element of an expression array must be a known expression tag. {}",
                EXPRESSION_ARRAY_HINT
            ),
        ));
    }
    Ok(tag)
}

#[inline(never)]
fn handle_expr_sequence(
    builder: &mut QueryBuilder,
    tuple: Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    let tag = expression_tag(&tuple, path)?;
    match tag.as_str() {
        "prop" => handle_prop_tuple(builder, &tuple, path),
        "ident" => handle_ident_tuple(builder, &tuple, path),
        "param" => handle_param_tuple(builder, &tuple, path),
        "lit" => handle_lit_tuple(builder, &tuple, path),
        "lit_date" | "lit_datetime" | "lit_localdatetime" | "lit_time" | "lit_localtime"
        | "lit_duration" => handle_lit_temporal_tuple(builder, &tuple, path, tag.as_str()),
        "lit_point" => handle_lit_point_tuple(builder, &tuple, path),
        "bin" => {
            check_spec_arity_bounded(
                &tuple,
                path,
                "expression 'bin'",
                4,
                4,
                "[bin, operator, left, right]",
            )?;
            let op_path = path.index(1);
            let op_str: String =
                extract_required_string(&tuple.get_item(1)?, &op_path, "a string operator")?;
            let op =
                parse_binary_op(&op_str).map_err(|e| path_value_error(&op_path, e.to_string()))?;
            let left =
                py_to_node_handle_depth(builder, &tuple.get_item(2)?, depth + 1, &path.index(2))?;
            let right =
                py_to_node_handle_depth(builder, &tuple.get_item(3)?, depth + 1, &path.index(3))?;
            Ok(builder.binary_expr(left, op, right))
        }
        "unary" => {
            check_spec_arity_bounded(
                &tuple,
                path,
                "expression 'unary'",
                3,
                3,
                "[unary, operator, operand]",
            )?;
            let op_path = path.index(1);
            let op_str: String =
                extract_required_string(&tuple.get_item(1)?, &op_path, "a string operator")?;
            let op =
                parse_unary_op(&op_str).map_err(|e| path_value_error(&op_path, e.to_string()))?;
            let operand =
                py_to_node_handle_depth(builder, &tuple.get_item(2)?, depth + 1, &path.index(2))?;
            Ok(builder.unary_expr(op, operand))
        }
        "fn" => handle_fn_tuple(builder, &tuple, depth, path),
        "case" => handle_case_tuple(builder, &tuple, depth, path),
        "list_comp" => handle_list_comp_tuple(builder, &tuple, depth, path),
        "pattern_comp" => handle_pattern_comp_tuple(builder, &tuple, depth, path),
        "exists" => handle_exists_tuple(builder, &tuple, depth, path),
        "count" => handle_count_tuple(builder, &tuple, depth, path),
        "collect_subquery" => handle_collect_subquery_tuple(builder, &tuple, depth, path),
        "list" => handle_list_literal_tuple(builder, &tuple, depth, path),
        "map" => handle_map_literal_tuple(builder, &tuple, depth, path),
        "map_proj" => handle_map_projection_tuple(builder, &tuple, depth, path),
        "alias" => {
            check_spec_arity_bounded(
                &tuple,
                path,
                "expression 'alias'",
                3,
                3,
                "[alias, expression, name]",
            )?;
            let _: String = extract_required_string(
                &tuple.get_item(2)?,
                &path.index(2),
                "a string alias name",
            )?;
            py_to_node_handle_depth(builder, &tuple.get_item(1)?, depth + 1, &path.index(1))
        }
        other => Err(path_error(
            path,
            format!(
                "Unknown expression tag '{other}': the first element of an expression array must be a known expression tag. {}",
                EXPRESSION_ARRAY_HINT
            ),
        )),
    }
}

fn parse_direction(dir_str: &str) -> PyResult<Direction> {
    match dir_str {
        "out" | "outgoing" | "->" => Ok(Direction::Outgoing),
        "in" | "incoming" | "<-" => Ok(Direction::Incoming),
        "undirected" | "both" | "-" | "--" => Ok(Direction::Undirected),
        other => Err(make_voyager_err(
            voyager_ogm::ErrorCode::InvalidClause,
            format!(
                "Invalid edge direction '{other}'. Expected 'outgoing' ('out', '->'), 'incoming' ('in', '<-'), or 'undirected' ('both', '-', '--')."
            ),
        )),
    }
}

fn relationship_spec_string(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<String> {
    let value = dict
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("Missing required key '{key}'")))?;
    extract_utf8_string(&value, "Relationship spec string")
}

fn relationship_spec_strings(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<String>> {
    let value = dict
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("Missing required key '{key}'")))?;
    extract_utf8_string_list(&value, "Relationship spec string list")
}

fn relationship_spec_optional_string(
    dict: &Bound<'_, PyDict>,
    key: &str,
) -> PyResult<Option<String>> {
    let Some(value) = dict.get_item(key)? else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    if let Ok(s) = value.cast::<PyString>() {
        return py_string_to_rust(s, "Relationship spec string").map(Some);
    }
    Ok(value.extract().ok())
}

fn selectin_spec_string(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<String> {
    let value = dict.get_item(key)?.ok_or_else(|| {
        make_voyager_err(
            voyager_ogm::ErrorCode::InvalidSpec,
            format!("Missing required key '{key}'"),
        )
    })?;
    extract_utf8_string(&value, "SelectInLoadSpec string")
}

fn selectin_spec_strings(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<String>> {
    let value = dict.get_item(key)?.ok_or_else(|| {
        make_voyager_err(
            voyager_ogm::ErrorCode::InvalidSpec,
            format!("Missing required key '{key}'"),
        )
    })?;
    extract_utf8_string_list(&value, "SelectInLoadSpec string list")
}

fn selectin_spec_optional_string(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<String>> {
    match dict.get_item(key)? {
        None => Ok(None),
        Some(value) if value.is_none() => Ok(None),
        Some(value) => extract_utf8_string(&value, "SelectInLoadSpec string").map(Some),
    }
}

fn selectin_spec_columns(
    dict: &Bound<'_, PyDict>,
    key: &str,
    required: bool,
) -> PyResult<Vec<(String, String)>> {
    match dict.get_item(key)? {
        None => {
            if required {
                Err(make_voyager_err(
                    voyager_ogm::ErrorCode::InvalidSpec,
                    format!("Missing required key '{key}'"),
                ))
            } else {
                Ok(Vec::new())
            }
        }
        Some(value) if value.is_none() => {
            if required {
                Err(make_voyager_err(
                    voyager_ogm::ErrorCode::InvalidSpec,
                    format!("Required key '{key}' cannot be None"),
                ))
            } else {
                Ok(Vec::new())
            }
        }
        Some(value) => {
            if let Ok(s) = value.cast::<PyString>() {
                py_string_to_rust(s, "SelectInLoadSpec column")?;
            }
            let items: Vec<Bound<'_, PyAny>> = value.extract()?;
            items
                .into_iter()
                .map(|item| {
                    let (name, column): (Bound<'_, PyString>, Bound<'_, PyString>) =
                        item.extract()?;
                    Ok((
                        py_string_to_rust(&name, "SelectInLoadSpec column")?,
                        py_string_to_rust(&column, "SelectInLoadSpec column")?,
                    ))
                })
                .collect()
        }
    }
}

fn relationship_spec_endpoint(
    dict: &Bound<'_, PyDict>,
    prefix: &str,
    require_key_value: bool,
) -> PyResult<RelationshipEndpoint> {
    let variable = relationship_spec_string(dict, prefix)?;
    let labels = relationship_spec_strings(dict, &format!("{prefix}_labels"))?;
    let key = if require_key_value {
        relationship_spec_string(dict, &format!("{prefix}_key"))?
    } else {
        relationship_spec_optional_string(dict, &format!("{prefix}_key"))?.unwrap_or_default()
    };
    let key_value = if require_key_value {
        let raw = dict
            .get_item(format!("{prefix}_key_value"))?
            .ok_or_else(|| {
                PyValueError::new_err(format!("Missing required key '{prefix}_key_value'"))
            })?;
        py_to_literal(&raw)?
    } else {
        LiteralValue::Null
    };
    Ok(RelationshipEndpoint::new(variable, labels, key, key_value))
}

fn relationship_spec_properties(dict: &Bound<'_, PyDict>) -> PyResult<Vec<(String, LiteralValue)>> {
    let Some(properties) = dict.get_item("properties")? else {
        return Ok(Vec::new());
    };
    if properties.is_none() {
        return Ok(Vec::new());
    }
    optional_property_list_to_literals(Some(&properties))
}

/// The labels or relationship types on one sequence path step.
///
/// A list keeps the legacy `string[]` meaning; a dict is the typed `LabelExpr`
/// object, parsed by the shared Query Spec validation core with fluent errors.
enum PathStepLabels {
    Legacy(Vec<String>),
    Expression(LabelExpression),
}

fn parse_path_step_labels(
    item: &Bound<'_, PyAny>,
    path: &SpecPath,
    kind: &str,
) -> PyResult<PathStepLabels> {
    if item.cast::<PyDict>().is_ok() {
        return Ok(PathStepLabels::Expression(py_to_label_expression(
            item, kind,
        )?));
    }
    let labels: Vec<String> = extract_required_string_list(
        item,
        path,
        "an array of string labels or a LabelExpr object",
    )?;
    Ok(PathStepLabels::Legacy(labels))
}

fn build_path_steps_into_builder(
    builder: &mut QueryBuilder,
    steps: &Bound<'_, PyTuple>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<()> {
    for (idx, step) in steps.iter().enumerate() {
        let step_path = path.index(idx);
        let tuple = expect_spec_array(&step, &step_path, "path step")?;
        let tag_path = step_path.index(0);
        let tag: String =
            extract_required_string(&tuple.get_item(0)?, &tag_path, "a string path step tag")?;
        match tag.as_str() {
            "node" => {
                check_spec_arity(
                    &tuple,
                    &step_path,
                    "path step 'node'",
                    3,
                    "[node, variable, labels, properties?]",
                )?;
                reject_extra_step_items(
                    &tuple,
                    &step_path,
                    "path step 'node'",
                    4,
                    "[node, variable, labels, properties]",
                )?;
                let var: Option<String> = extract_required_optional_string(
                    &tuple.get_item(1)?,
                    &step_path.index(1),
                    "a string or null variable",
                )?;
                let labels =
                    parse_path_step_labels(&tuple.get_item(2)?, &step_path.index(2), "node label")?;
                let properties = parse_step_properties(
                    builder,
                    &tuple,
                    3,
                    depth,
                    &step_path,
                    "path step 'node'",
                )?;
                match (labels, properties.is_empty()) {
                    (PathStepLabels::Legacy(labels), true) => {
                        builder.node(var, labels);
                    }
                    (PathStepLabels::Legacy(labels), false) => {
                        builder.node_with_prop_exprs(var, labels, properties);
                    }
                    (PathStepLabels::Expression(expr), true) => {
                        builder.node_expr(var, expr);
                    }
                    (PathStepLabels::Expression(expr), false) => {
                        builder.node_expr_with_prop_exprs(var, expr, properties);
                    }
                }
            }
            "edge" => {
                check_spec_arity(
                    &tuple,
                    &step_path,
                    "path step 'edge'",
                    3,
                    "[edge, direction, types, variable?, min_hops?, max_hops?, properties?]",
                )?;
                reject_extra_step_items(
                    &tuple,
                    &step_path,
                    "path step 'edge'",
                    7,
                    "[edge, direction, types, variable, min_hops, max_hops, properties]",
                )?;
                let dir_path = step_path.index(1);
                let dir_str: String = extract_required_string(
                    &tuple.get_item(1)?,
                    &dir_path,
                    "a string edge direction",
                )?;
                let dir =
                    parse_direction(&dir_str).map_err(|e| path_error(&dir_path, e.to_string()))?;
                let edge_types = parse_path_step_labels(
                    &tuple.get_item(2)?,
                    &step_path.index(2),
                    "relationship type",
                )?;
                let var: Option<String> = match optional_step_item(&tuple, 3)? {
                    Some(item) => extract_required_optional_string(
                        &item,
                        &step_path.index(3),
                        "a string or null variable",
                    )?,
                    None => None,
                };
                let min_hops: Option<u32> = match optional_step_item(&tuple, 4)? {
                    Some(item) => extract_required(
                        &item,
                        &step_path.index(4),
                        "a non-negative integer or null",
                    )?,
                    None => None,
                };
                let max_hops: Option<Result<Option<u32>, ()>> = match optional_step_item(&tuple, 5)?
                {
                    Some(item) => {
                        if item.is_none() {
                            Some(Ok(None))
                        } else if item.is_instance_of::<PyString>() {
                            let s = extract_utf8_string(&item, "Path step hop bound")?;
                            if s == "unbounded" {
                                Some(Err(()))
                            } else {
                                return Err(PyTypeError::new_err(format!(
                                    "expected a non-negative integer, null, or 'unbounded', got {}",
                                    json_type_name(&item)
                                )));
                            }
                        } else if let Ok(n) = item.extract::<u32>() {
                            Some(Ok(Some(n)))
                        } else {
                            return Err(PyTypeError::new_err(format!(
                                "expected a non-negative integer, null, or 'unbounded', got {}",
                                json_type_name(&item)
                            )));
                        }
                    }
                    None => None,
                };
                let properties = parse_step_properties(
                    builder,
                    &tuple,
                    6,
                    depth,
                    &step_path,
                    "path step 'edge'",
                )?;
                match (dir, edge_types, properties.is_empty()) {
                    (Direction::Outgoing, PathStepLabels::Legacy(types), true) => {
                        builder.to(types, var)
                    }
                    (Direction::Incoming, PathStepLabels::Legacy(types), true) => {
                        builder.from(types, var)
                    }
                    (Direction::Undirected, PathStepLabels::Legacy(types), true) => {
                        builder.edge(types, var)
                    }
                    (Direction::Outgoing, PathStepLabels::Legacy(types), false) => {
                        builder.to_with_prop_exprs(types, var, properties)
                    }
                    (Direction::Incoming, PathStepLabels::Legacy(types), false) => {
                        builder.from_with_prop_exprs(types, var, properties)
                    }
                    (Direction::Undirected, PathStepLabels::Legacy(types), false) => {
                        builder.edge_with_prop_exprs(types, var, properties)
                    }
                    (Direction::Outgoing, PathStepLabels::Expression(expr), true) => {
                        builder.to_expr(expr, var)
                    }
                    (Direction::Incoming, PathStepLabels::Expression(expr), true) => {
                        builder.from_expr(expr, var)
                    }
                    (Direction::Undirected, PathStepLabels::Expression(expr), true) => {
                        builder.edge_expr(expr, var)
                    }
                    (Direction::Outgoing, PathStepLabels::Expression(expr), false) => {
                        builder.to_expr_with_prop_exprs(expr, var, properties)
                    }
                    (Direction::Incoming, PathStepLabels::Expression(expr), false) => {
                        builder.from_expr_with_prop_exprs(expr, var, properties)
                    }
                    (Direction::Undirected, PathStepLabels::Expression(expr), false) => {
                        builder.edge_expr_with_prop_exprs(expr, var, properties)
                    }
                };
                match (min_hops, max_hops) {
                    (Some(min), Some(Ok(Some(max)))) => {
                        builder.hops_opt(Some(min), Some(max));
                    }
                    (Some(min), Some(Err(()))) => {
                        builder.hops_opt(Some(min), None);
                    }
                    (Some(min), Some(Ok(None)) | None) => {
                        builder.hops_opt(Some(min), Some(min));
                    }
                    (None, Some(Ok(Some(max)))) => {
                        builder.hops_opt(Some(1), Some(max));
                    }
                    (None, Some(Err(()))) => {
                        builder.hops_opt(Some(1), None);
                    }
                    (None, Some(Ok(None)) | None) => {}
                }
            }
            other => {
                return Err(path_error(
                    &tag_path,
                    format!("Unknown path step tag: '{other}'. Expected 'node' or 'edge'."),
                ));
            }
        }
    }
    Ok(())
}

fn build_path_from_py(
    builder: &mut QueryBuilder,
    spec: &Bound<'_, PyAny>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    let target = if let Ok(native) = spec.getattr("_native") {
        native
    } else {
        spec.clone()
    };
    if let Ok(py_builder) = target.extract::<PyRef<PyQueryBuilder>>() {
        let sub = py_builder.inner.clone();
        let (sub_arena, sub_handle) = sub.try_build_unchecked().map_err(core_err_to_py)?;
        let sub_h = builder.import_subarena(sub_arena, sub_handle);
        return Ok(sub_h);
    }
    if let Some(steps) = as_spec_sequence(spec) {
        let mut err: Option<PyErr> = None;
        let sub_h = builder.subquery(|q| {
            if let Err(e) = build_path_steps_into_builder(q, &steps, depth, path) {
                err = Some(e);
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(sub_h)
    } else {
        py_to_node_handle_depth(builder, spec, depth, path)
    }
}

fn build_subquery_from_py(
    builder: &mut QueryBuilder,
    spec: &Bound<'_, PyAny>,
    depth: usize,
    path: &SpecPath,
) -> PyResult<NodeHandle> {
    let target = if let Ok(native) = spec.getattr("_native") {
        native
    } else {
        spec.clone()
    };
    if let Ok(py_builder) = target.extract::<PyRef<PyQueryBuilder>>() {
        let sub = py_builder.inner.clone();
        let (sub_arena, sub_handle) = sub.try_build_unchecked().map_err(core_err_to_py)?;
        let sub_h = builder.import_subarena(sub_arena, sub_handle);
        return Ok(sub_h);
    }
    if let Ok(dict) = spec.cast::<PyDict>() {
        let nested = py_spec_to_json_value_depth(dict.as_any(), depth)?;
        let nested_builder =
            voyager_ogm::spec::build_nested_query(&nested).map_err(spec_error_to_py)?;
        let (nested_arena, nested_handle) = nested_builder
            .try_build_unchecked()
            .map_err(core_err_to_py)?;
        Ok(builder.import_subarena(nested_arena, nested_handle))
    } else if let Some(steps) = as_spec_sequence(spec) {
        let mut err: Option<PyErr> = None;
        let sub_h = builder.subquery(|q| {
            q.r#match();
            if let Err(e) = build_path_steps_into_builder(q, &steps, depth, path) {
                err = Some(e);
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(sub_h)
    } else {
        py_to_node_handle_depth(builder, spec, depth, path)
    }
}

fn literal_to_py<'py>(lit: &LiteralValue, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    match lit {
        LiteralValue::Null => Ok(py.None().into_bound(py)),
        LiteralValue::Bool(b) => Ok(b.into_pyobject(py)?.to_owned().into_any()),
        LiteralValue::Int64(i) => Ok(i.into_pyobject(py)?.to_owned().into_any()),
        LiteralValue::Float64(f) => Ok(f.into_pyobject(py)?.to_owned().into_any()),
        LiteralValue::String(s) => Ok(s.into_pyobject(py)?.to_owned().into_any()),
        LiteralValue::ParameterRef(p) => Ok(p.into_pyobject(py)?.to_owned().into_any()),
        LiteralValue::List(l) => {
            let list = PyList::empty(py);
            for item in l {
                list.append(literal_to_py(item, py)?)?;
            }
            Ok(list.into_any())
        }
        LiteralValue::Map(m) => {
            let dict = PyDict::new(py);
            for (k, v) in m {
                dict.set_item(k, literal_to_py(v, py)?)?;
            }
            Ok(dict.into_any())
        }
        LiteralValue::Date(value)
        | LiteralValue::DateTime(value)
        | LiteralValue::LocalDateTime(value)
        | LiteralValue::Time(value)
        | LiteralValue::LocalTime(value)
        | LiteralValue::Duration(value) => Ok(value.into_pyobject(py)?.to_owned().into_any()),
        LiteralValue::Point2D { srid, x, y } => {
            let dict = PyDict::new(py);
            if matches!(*srid, 4326 | 4979) {
                dict.set_item("latitude", *y)?;
                dict.set_item("longitude", *x)?;
            } else {
                dict.set_item("x", *x)?;
                dict.set_item("y", *y)?;
            }
            Ok(dict.into_any())
        }
        LiteralValue::Point3D { srid, x, y, z } => {
            let dict = PyDict::new(py);
            if matches!(*srid, 4326 | 4979) {
                dict.set_item("latitude", *y)?;
                dict.set_item("longitude", *x)?;
                dict.set_item("height", *z)?;
            } else {
                dict.set_item("x", *x)?;
                dict.set_item("y", *y)?;
                dict.set_item("z", *z)?;
            }
            Ok(dict.into_any())
        }
        _ => Err(PyValueError::new_err(format!(
            "Unsupported LiteralValue variant: {lit:?}"
        ))),
    }
}

/// Converts a Query Spec value into its Python representation.
///
/// Objects are inserted in order so a pattern property map keeps the order the
/// emitters use when they assign parameter names.
fn spec_value_to_py<'py>(py: Python<'py>, value: &SpecValue) -> PyResult<Bound<'py, PyAny>> {
    match value {
        SpecValue::Null => Ok(py.None().into_bound(py)),
        SpecValue::Bool(value) => Ok(value.into_pyobject(py)?.to_owned().into_any()),
        SpecValue::Int(value) => Ok(value.into_pyobject(py)?.to_owned().into_any()),
        SpecValue::Float(value) => {
            if value.is_finite() {
                Ok(value.into_pyobject(py)?.to_owned().into_any())
            } else {
                let token = if value.is_nan() {
                    "NaN"
                } else if value.is_sign_negative() {
                    "-Infinity"
                } else {
                    "Infinity"
                };
                let dict = PyDict::new(py);
                dict.set_item("$voyager_float", token)?;
                Ok(dict.into_any())
            }
        }
        SpecValue::String(value) => Ok(value.into_pyobject(py)?.to_owned().into_any()),
        SpecValue::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(spec_value_to_py(py, item)?)?;
            }
            Ok(list.into_any())
        }
        SpecValue::Object(members) => {
            let dict = PyDict::new(py);
            for (key, value) in members {
                dict.set_item(key, spec_value_to_py(py, value)?)?;
            }
            Ok(dict.into_any())
        }
        _ => Err(PyValueError::new_err(format!(
            "Unsupported SpecValue variant: {value:?}"
        ))),
    }
}

fn topology_to_py_dict<'py>(
    topology: &GraphTopology,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    result.set_item("version", topology.version)?;
    let nodes_list = PyList::empty(py);
    let edges_list = PyList::empty(py);

    for node in &topology.nodes {
        let node_dict = PyDict::new(py);
        node_dict.set_item("id", &node.id)?;
        node_dict.set_item("label", &node.label)?;
        let labels_list = PyList::empty(py);
        for l in &node.labels {
            labels_list.append(l)?;
        }
        node_dict.set_item("labels", labels_list)?;
        node_dict.set_item("group", &node.group)?;
        node_dict.set_item("size", node.size)?;

        let props_dict = PyDict::new(py);
        for (k, v) in &node.properties {
            props_dict.set_item(k, literal_to_py(v, py)?)?;
        }
        node_dict.set_item("properties", props_dict)?;

        let data_dict = PyDict::new(py);
        for (k, v) in &node.data {
            data_dict.set_item(k, literal_to_py(v, py)?)?;
        }
        node_dict.set_item("data", data_dict)?;

        nodes_list.append(node_dict)?;
    }

    for edge in &topology.edges {
        let edge_dict = PyDict::new(py);
        edge_dict.set_item("id", &edge.id)?;
        edge_dict.set_item("source", &edge.source)?;
        edge_dict.set_item("target", &edge.target)?;
        edge_dict.set_item("label", &edge.label)?;
        let types_list = PyList::empty(py);
        for t in &edge.types {
            types_list.append(t)?;
        }
        edge_dict.set_item("types", types_list)?;
        let dir_str = match edge.direction {
            Direction::Outgoing => "outgoing",
            Direction::Incoming => "incoming",
            Direction::Undirected => "undirected",
        };
        edge_dict.set_item("direction", dir_str)?;
        edge_dict.set_item("color", &edge.color)?;
        edge_dict.set_item("min_hops", edge.min_hops)?;
        edge_dict.set_item("max_hops", edge.max_hops)?;

        let props_dict = PyDict::new(py);
        for (k, v) in &edge.properties {
            props_dict.set_item(k, literal_to_py(v, py)?)?;
        }
        edge_dict.set_item("properties", props_dict)?;

        let data_dict = PyDict::new(py);
        for (k, v) in &edge.data {
            data_dict.set_item(k, literal_to_py(v, py)?)?;
        }
        edge_dict.set_item("data", data_dict)?;

        edges_list.append(edge_dict)?;
    }

    result.set_item("nodes", nodes_list)?;
    result.set_item("edges", edges_list)?;
    Ok(result)
}

fn topology_from_query_and_optional_dialect(
    query: &str,
    dialect: Option<&str>,
) -> PyResult<GraphTopology> {
    match dialect {
        Some(raw) => {
            let parsed = raw
                .parse::<voyager_ogm::Dialect>()
                .map_err(core_err_to_py)?;
            Ok(GraphTopology::from_query_str_for_dialect(query, parsed))
        }
        None => Ok(GraphTopology::from_query_str(query)),
    }
}

/// Extracts graph node and edge topology from a raw query string without external parsers.
///
/// When `dialect` is omitted, SQL/PGQ and AGE forms are inferred and other queries use
/// dialect-neutral rules that treat `--` as a line comment; pass `dialect="cypher"` for
/// undirected Cypher patterns such as `(a)--(b)`.
#[pyfunction]
#[pyo3(signature = (query, dialect=None))]
fn extract_topology_from_query<'py>(
    query: &str,
    dialect: Option<&str>,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let topology = topology_from_query_and_optional_dialect(query, dialect)?;
    topology_to_py_dict(&topology, py)
}

fn conformance_report_to_py_dict<'py>(
    report: &ConformanceReport,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    result.set_item("is_valid", report.is_valid)?;

    let diags_list = PyList::empty(py);
    for diag in &report.diagnostics {
        let d = PyDict::new(py);
        d.set_item("severity", diag.severity.as_str())?;
        d.set_item("code", &diag.code)?;
        d.set_item("message", &diag.message)?;
        d.set_item("entity_id", &diag.entity_id)?;
        d.set_item("suggestion", &diag.suggestion)?;
        diags_list.append(d)?;
    }
    result.set_item("diagnostics", diags_list)?;

    let errors_list = PyList::empty(py);
    for err in report.error_messages() {
        errors_list.append(err)?;
    }
    result.set_item("errors", errors_list)?;

    let warnings_list = PyList::empty(py);
    for warn in report.warning_messages() {
        warnings_list.append(warn)?;
    }
    result.set_item("warnings", warnings_list)?;

    Ok(result)
}

/// Validates a raw query string against the schema registry.
///
/// Pass `dialect="cypher"` for undirected Cypher patterns such as `(a)--(b)`.
#[pyfunction]
#[pyo3(signature = (query, registry=None, dialect=None))]
fn validate_query_against_schema<'py>(
    query: &str,
    registry: Option<&PyNativeSchemaRegistry>,
    dialect: Option<&str>,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let topology = topology_from_query_and_optional_dialect(query, dialect)?;
    let reg = match registry {
        Some(r) => r.registry(),
        None => global_schema_registry(),
    };
    let report = reg.validate_topology(&topology);
    conformance_report_to_py_dict(&report, py)
}

/// Native Rust Query Builder exposed to Python.
#[pyclass(name = "NativeQueryBuilder", from_py_object)]
#[derive(Default, Clone)]
pub struct PyQueryBuilder {
    inner: QueryBuilder,
}

impl PyQueryBuilder {
    fn take_builder_error(&mut self) -> PyResult<()> {
        if let Some(msg) = self.inner.take_build_error() {
            return Err(make_voyager_err(voyager_ogm::ErrorCode::InvalidClause, msg));
        }
        Ok(())
    }
}

#[pymethods]
impl PyQueryBuilder {
    #[new]
    fn new() -> Self {
        Self {
            inner: QueryBuilder::new(),
        }
    }

    /// Appends a MATCH clause to the query.
    fn r#match(&mut self) -> PyResult<()> {
        self.inner.r#match();
        self.take_builder_error()
    }

    /// Appends an OPTIONAL MATCH clause to the query.
    fn optional_match(&mut self) -> PyResult<()> {
        self.inner.optional_match();
        self.take_builder_error()
    }

    /// Separates multiple graph patterns within the current MATCH or CREATE clause.
    fn pattern(&mut self) {
        self.inner.pattern();
    }

    /// Returns whether the builder contains any mutating clause.
    fn has_mutations(&self) -> bool {
        self.inner.has_mutations()
    }

    /// Returns whether the builder contains a destructive clause.
    fn has_destructive_mutations(&self) -> bool {
        self.inner.has_destructive_mutations()
    }

    /// Returns the first mutating clause keyword, if any.
    fn first_mutation_clause(&self) -> Option<&'static str> {
        self.inner.first_mutation_clause()
    }

    /// Returns the first destructive clause keyword, if any.
    fn first_destructive_clause(&self) -> Option<&'static str> {
        self.inner.first_destructive_clause()
    }

    /// Sets the query execution mode to explain.
    fn explain(&mut self) {
        self.inner.explain();
    }

    /// Sets the query execution mode to profile.
    fn profile(&mut self) {
        self.inner.profile();
    }

    /// Returns the current execution mode name.
    fn execution_mode(&self) -> &'static str {
        self.inner.execution_mode().as_str()
    }

    /// Returns the current clause mode, if one has been started.
    fn clause_mode(&self) -> Option<&'static str> {
        self.inner.clause_mode()
    }

    /// Returns the variable bound by the most recent MERGE clause, if any.
    fn last_merged_variable(&self) -> Option<String> {
        self.inner.last_merged_variable()
    }

    /// Returns whether ``var`` is already declared in the query scope.
    fn is_variable_declared(
        &self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
    ) -> bool {
        self.inner.is_variable_declared(&var)
    }

    /// Returns whether this builder contains a UNION or UNION ALL branch.
    fn has_union(&self) -> bool {
        self.inner.has_union()
    }

    /// Returns variables bound to nodes carrying all of ``labels``.
    fn find_variables_by_labels(
        &self,
        #[pyo3(from_py_with = extract_query_string_list)] labels: Vec<String>,
    ) -> Vec<String> {
        self.inner.find_variables_by_labels(&labels)
    }

    /// Returns an independent copy of this builder.
    fn clone_builder(&self) -> Self {
        self.clone()
    }

    fn __copy__(&self) -> Self {
        self.clone()
    }

    fn __deepcopy__(&self, _memo: &Bound<'_, PyAny>) -> Self {
        self.clone()
    }

    /// Combines this query with `other` using UNION (deduplicated rows).
    fn union(&mut self, other: &Bound<'_, PyQueryBuilder>) -> PyResult<()> {
        let other = other.borrow().inner.clone();
        self.inner.union(other);
        self.take_builder_error()
    }

    /// Combines this query with `other` using UNION ALL (duplicates kept).
    fn union_all(&mut self, other: &Bound<'_, PyQueryBuilder>) -> PyResult<()> {
        let other = other.borrow().inner.clone();
        self.inner.union_all(other);
        self.take_builder_error()
    }

    /// Imports MATCH patterns from ``other``, returning the variables declared.
    #[pyo3(signature = (other, seen_vars=None))]
    fn import_match_patterns(
        &mut self,
        other: &Bound<'_, PyQueryBuilder>,
        #[pyo3(from_py_with = extract_query_optional_string_list)] seen_vars: Option<Vec<String>>,
    ) -> PyResult<Vec<String>> {
        let mut other_ref = other.borrow_mut();
        let mut vars_set: std::collections::HashSet<String> =
            seen_vars.unwrap_or_default().into_iter().collect();
        self.inner
            .import_match_patterns(&mut other_ref.inner, &mut vars_set);
        self.take_builder_error()?;
        Ok(vars_set.into_iter().collect())
    }

    /// Appends a node pattern with optional variable, labels and properties.
    #[pyo3(signature = (variable=None, labels=vec![], properties=None))]
    fn node(
        &mut self,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        #[pyo3(from_py_with = extract_query_string_list)] labels: Vec<String>,
        properties: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        if let Some(props) = properties {
            let props_lit = optional_property_list_to_literals(Some(props))?;
            self.inner.node_with_props(variable, labels, props_lit);
        } else {
            self.inner.node(variable, labels);
        }
        Ok(())
    }

    /// Appends a node pattern with a typed label expression.
    #[pyo3(signature = (expr, variable=None, properties=None))]
    fn node_label_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        #[pyo3(from_py_with = extract_optional_property_pairs)] properties: Option<
            PropertyPairs<'_>,
        >,
    ) -> PyResult<()> {
        let label_expr = py_to_label_expression(expr, "node label")?;
        let handles = label_expr_property_handles(&mut self.inner, properties)?;
        if handles.is_empty() {
            self.inner.node_expr(variable, label_expr);
        } else {
            self.inner
                .node_expr_with_prop_exprs(variable, label_expr, handles);
        }
        Ok(())
    }

    /// Appends an outgoing relationship traversal.
    #[pyo3(signature = (edge_types=vec![], variable=None, properties=None))]
    fn to(
        &mut self,
        #[pyo3(from_py_with = extract_query_string_list)] edge_types: Vec<String>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        properties: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        if let Some(props) = properties {
            let props_lit = optional_property_list_to_literals(Some(props))?;
            self.inner.to_with_props(edge_types, variable, props_lit);
        } else {
            self.inner.to(edge_types, variable);
        }
        Ok(())
    }

    /// Appends an outgoing relationship with a typed type expression.
    #[pyo3(signature = (expr, variable=None, properties=None))]
    fn out_label_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        #[pyo3(from_py_with = extract_optional_property_pairs)] properties: Option<
            PropertyPairs<'_>,
        >,
    ) -> PyResult<()> {
        let label_expr = py_to_label_expression(expr, "relationship type")?;
        let handles = label_expr_property_handles(&mut self.inner, properties)?;
        if handles.is_empty() {
            self.inner.to_expr(label_expr, variable);
        } else {
            self.inner
                .to_expr_with_prop_exprs(label_expr, variable, handles);
        }
        Ok(())
    }

    #[allow(clippy::wrong_self_convention)]
    /// Appends an incoming relationship traversal.
    #[pyo3(signature = (edge_types=vec![], variable=None, properties=None))]
    fn from_edge(
        &mut self,
        #[pyo3(from_py_with = extract_query_string_list)] edge_types: Vec<String>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        properties: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        if let Some(props) = properties {
            let props_lit = optional_property_list_to_literals(Some(props))?;
            self.inner.from_with_props(edge_types, variable, props_lit);
        } else {
            self.inner.from(edge_types, variable);
        }
        Ok(())
    }

    /// Appends an incoming relationship with a typed type expression.
    #[pyo3(signature = (expr, variable=None, properties=None))]
    fn in_label_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        #[pyo3(from_py_with = extract_optional_property_pairs)] properties: Option<
            PropertyPairs<'_>,
        >,
    ) -> PyResult<()> {
        let label_expr = py_to_label_expression(expr, "relationship type")?;
        let handles = label_expr_property_handles(&mut self.inner, properties)?;
        if handles.is_empty() {
            self.inner.from_expr(label_expr, variable);
        } else {
            self.inner
                .from_expr_with_prop_exprs(label_expr, variable, handles);
        }
        Ok(())
    }

    /// Appends an undirected relationship traversal.
    #[pyo3(signature = (edge_types=vec![], variable=None, properties=None))]
    fn edge(
        &mut self,
        #[pyo3(from_py_with = extract_query_string_list)] edge_types: Vec<String>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        properties: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        if let Some(props) = properties {
            let props_lit = optional_property_list_to_literals(Some(props))?;
            self.inner.edge_with_props(edge_types, variable, props_lit);
        } else {
            self.inner.edge(edge_types, variable);
        }
        Ok(())
    }

    /// Appends an undirected relationship with a typed type expression.
    #[pyo3(signature = (expr, variable=None, properties=None))]
    fn edge_label_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        #[pyo3(from_py_with = extract_optional_property_pairs)] properties: Option<
            PropertyPairs<'_>,
        >,
    ) -> PyResult<()> {
        let label_expr = py_to_label_expression(expr, "relationship type")?;
        let handles = label_expr_property_handles(&mut self.inner, properties)?;
        if handles.is_empty() {
            self.inner.edge_expr(label_expr, variable);
        } else {
            self.inner
                .edge_expr_with_prop_exprs(label_expr, variable, handles);
        }
        Ok(())
    }

    /// Sets the variable-length relationship hop bounds.
    #[pyo3(signature = (min=None, max=None))]
    fn hops(&mut self, min: Option<u32>, max: Option<u32>) {
        let min = if min.is_none() && max.is_some() {
            Some(1)
        } else {
            min
        };
        self.inner.hops_opt(min, max);
    }

    /// Appends a TRAIL path mode, optionally naming the path variable.
    #[pyo3(signature = (variable=None))]
    fn trail(
        &mut self,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
    ) {
        self.inner.trail();
        if let Some(v) = variable {
            self.inner.path_variable(v);
        }
    }

    /// Appends a SIMPLE path mode, optionally naming the path variable.
    #[pyo3(signature = (variable=None))]
    fn simple(
        &mut self,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
    ) {
        self.inner.simple();
        if let Some(v) = variable {
            self.inner.path_variable(v);
        }
    }

    /// Appends an ACYCLIC path mode, optionally naming the path variable.
    #[pyo3(signature = (variable=None))]
    fn acyclic(
        &mut self,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
    ) {
        self.inner.acyclic();
        if let Some(v) = variable {
            self.inner.path_variable(v);
        }
    }

    /// Appends a WALK path mode, optionally naming the path variable.
    #[pyo3(signature = (variable=None))]
    fn walk(
        &mut self,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
    ) {
        self.inner.walk();
        if let Some(v) = variable {
            self.inner.path_variable(v);
        }
    }

    /// Sets the explicit path variable name.
    fn path_variable(&mut self, #[pyo3(from_py_with = extract_query_string)] variable: String) {
        self.inner.path_variable(variable);
    }

    /// Sets the path search mode (``trail``, ``simple``, ``acyclic``, ``walk`` or ``none``).
    fn path_mode(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] mode: String,
    ) -> PyResult<()> {
        let m = match mode.to_ascii_lowercase().as_str() {
            "trail" => voyager_ogm::ast::PathMode::Trail,
            "simple" => voyager_ogm::ast::PathMode::Simple,
            "acyclic" => voyager_ogm::ast::PathMode::Acyclic,
            "walk" => voyager_ogm::ast::PathMode::Walk,
            "none" | "" => voyager_ogm::ast::PathMode::None,
            other => {
                return Err(PyValueError::new_err(format!(
                    "Unknown path mode '{other}'. Expected trail, simple, acyclic, walk, or none."
                )));
            }
        };
        self.inner.path_mode(m);
        Ok(())
    }

    /// Returns the configured path search mode, if any.
    fn get_path_mode(&self) -> Option<String> {
        self.inner.get_path_mode()
    }

    /// Appends an arbitrary expression predicate to the WHERE clause.
    fn where_expr(&mut self, expr: &Bound<'_, PyAny>) -> PyResult<()> {
        let h = py_to_node_handle(&mut self.inner, expr)?;
        self.inner.where_expr(h);
        Ok(())
    }

    /// Appends an expression projection to the current WITH or RETURN clause.
    #[pyo3(signature = (expr, alias=None))]
    fn select_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_optional_string)] alias: Option<String>,
    ) -> PyResult<()> {
        if let Ok(tuple) = expr.cast::<PyTuple>() {
            let tag = extract_optional_string_lenient(&tuple.get_item(0)?, "Query string")?;
            if tag.as_deref() == Some("agg") {
                check_spec_arity_bounded(
                    tuple,
                    &SpecPath::fluent(),
                    "projection 'agg'",
                    4,
                    4,
                    "[agg, expression, func, alias]",
                )?;
                let func = extract_utf8_string(&tuple.get_item(2)?, "Aggregation function")?;
                let agg = parse_aggregation_func(&func)?;
                let tuple_alias =
                    extract_optional_string_lenient(&tuple.get_item(3)?, "Projection alias")?;
                let inner = tuple.get_item(1)?;
                let h = py_to_node_handle(&mut self.inner, &inner)?;
                self.inner.select_aggregate(h, agg, alias.or(tuple_alias));
                return Ok(());
            }
            if tag.as_deref() == Some("alias") {
                let inner = tuple.get_item(1)?;
                let tuple_alias =
                    extract_optional_string_lenient(&tuple.get_item(2)?, "Projection alias")?;
                let inner_h = py_to_node_handle(&mut self.inner, &inner)?;
                self.inner.select_expr(inner_h, alias.or(tuple_alias));
                return Ok(());
            }
        }
        let h = py_to_node_handle(&mut self.inner, expr)?;
        self.inner.select_expr(h, alias);
        Ok(())
    }

    /// Alias for ``select_expr`` for callers projecting custom expressions.
    #[pyo3(signature = (expr, alias=None))]
    fn custom_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_optional_string)] alias: Option<String>,
    ) -> PyResult<()> {
        self.select_expr(expr, alias)
    }

    /// Appends the wildcard projection `*` to the current WITH or RETURN clause.
    fn wildcard(&mut self) {
        self.inner.select_wildcard();
    }

    /// Appends ``var.prop <op> val`` to the WHERE clause.
    fn where_property(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        #[pyo3(from_py_with = extract_query_string)] op: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let op_parsed = parse_binary_op(&op)?;
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, op_parsed, lit);
        Ok(())
    }

    /// Appends ``var.prop = val`` to the WHERE clause.
    fn where_eq(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::Eq, lit);
        Ok(())
    }

    /// Appends ``var.prop > val`` to the WHERE clause.
    fn where_gt(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::Gt, lit);
        Ok(())
    }

    /// Appends ``var.prop >= val`` to the WHERE clause.
    fn where_gte(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::Gte, lit);
        Ok(())
    }

    /// Appends ``var.prop < val`` to the WHERE clause.
    fn where_lt(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::Lt, lit);
        Ok(())
    }

    /// Appends ``var.prop <= val`` to the WHERE clause.
    fn where_lte(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::Lte, lit);
        Ok(())
    }

    /// Appends ``var.prop <> val`` to the WHERE clause.
    fn where_ne(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::Neq, lit);
        Ok(())
    }

    /// Appends ``var.prop IN val`` to the WHERE clause.
    fn where_in(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::In, lit);
        Ok(())
    }

    /// Appends ``var.prop NOT IN val`` to the WHERE clause.
    fn where_not_in(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.where_property(var, prop, BinaryOp::NotIn, lit);
        Ok(())
    }

    /// Appends a CONTAINS string predicate to the WHERE clause.
    fn where_contains(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        #[pyo3(from_py_with = extract_query_string)] val: String,
    ) {
        self.inner.where_contains(var, prop, val);
    }

    /// Appends a STARTS WITH string predicate to the WHERE clause.
    fn where_starts_with(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        #[pyo3(from_py_with = extract_query_string)] val: String,
    ) {
        self.inner
            .where_property(var, prop, BinaryOp::StartsWith, LiteralValue::String(val));
    }

    /// Appends an ENDS WITH string predicate to the WHERE clause.
    fn where_ends_with(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        #[pyo3(from_py_with = extract_query_string)] val: String,
    ) {
        self.inner
            .where_property(var, prop, BinaryOp::EndsWith, LiteralValue::String(val));
    }

    /// Starts or appends a WITH clause.
    fn with_(&mut self) -> PyResult<()> {
        self.inner.r#with();
        self.take_builder_error()
    }

    /// Starts or appends a RETURN clause.
    fn return_(&mut self) {
        self.inner.r#return();
    }

    /// Starts a CREATE clause.
    fn create(&mut self) {
        self.inner.create();
    }

    /// Starts a MERGE clause.
    fn merge(&mut self) {
        self.inner.merge();
    }

    /// Appends a CREATE relationship between two bound variables.
    #[pyo3(signature = (source, rel_type, target, direction="outgoing".to_string(), variable=None, properties=None))]
    fn create_relationship(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] source: String,
        #[pyo3(from_py_with = extract_query_string)] rel_type: String,
        #[pyo3(from_py_with = extract_query_string)] target: String,
        #[pyo3(from_py_with = extract_query_string)] direction: String,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        #[pyo3(from_py_with = extract_optional_property_pairs)] properties: Option<
            PropertyPairs<'_>,
        >,
    ) -> PyResult<()> {
        let direction = parse_direction(&direction)?;
        let properties = property_pairs_to_literals(properties)?;
        self.inner
            .create_relationship(source, rel_type, direction, variable, target, properties)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Appends a MERGE relationship between two bound variables.
    #[pyo3(signature = (source, rel_type, target, direction="outgoing".to_string(), variable=None, properties=None))]
    fn merge_relationship(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] source: String,
        #[pyo3(from_py_with = extract_query_string)] rel_type: String,
        #[pyo3(from_py_with = extract_query_string)] target: String,
        #[pyo3(from_py_with = extract_query_string)] direction: String,
        #[pyo3(from_py_with = extract_query_optional_string)] variable: Option<String>,
        properties: Option<Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let direction = parse_direction(&direction)?;
        let mut parts = MergeRelationshipProperties::new();
        if let Some(bundle) = properties {
            if let Ok(s) = bundle.cast::<PyString>() {
                py_string_to_rust(s, "Merge relationship properties")?;
            }
            let bundle = bundle.cast::<PyTuple>().map_err(|_| {
                PyTypeError::new_err(
                    "merge_relationship properties must be a (key, shared, create_only) tuple of property lists",
                )
            })?;
            if bundle.len() != 3 {
                return Err(PyTypeError::new_err(
                    "merge_relationship properties must be a (key, shared, create_only) tuple of property lists",
                ));
            }
            parts.key = property_list_to_literals(&bundle.get_item(0)?)?;
            parts.shared = property_list_to_literals(&bundle.get_item(1)?)?;
            parts.create_only = property_list_to_literals(&bundle.get_item(2)?)?;
        }
        self.inner
            .merge_relationship(source, rel_type, direction, variable, target, parts)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Appends a relationship navigation pattern described by ``spec``.
    fn navigate_relationship(&mut self, spec: &Bound<'_, PyDict>) -> PyResult<()> {
        let source = relationship_spec_endpoint(spec, "source", true)?;
        let target = relationship_spec_endpoint(spec, "target", false)?;
        let direction = parse_direction(&relationship_spec_string(spec, "direction")?)?;
        self.inner.navigate_relationship(
            &RelationshipNavigationSpec::new(
                source,
                target,
                relationship_spec_string(spec, "rel_type")?,
                direction,
            )
            .with_rel_variable(relationship_spec_optional_string(spec, "rel_variable")?),
        );
        self.take_builder_error()
    }

    /// Appends a relationship connect mutation described by ``spec``.
    fn connect_relationship(&mut self, spec: &Bound<'_, PyDict>) -> PyResult<()> {
        let source = relationship_spec_endpoint(spec, "source", true)?;
        let target = relationship_spec_endpoint(spec, "target", true)?;
        let direction = parse_direction(&relationship_spec_string(spec, "direction")?)?;
        self.inner
            .connect_relationship(
                &RelationshipConnectSpec::new(
                    source,
                    target,
                    relationship_spec_string(spec, "rel_type")?,
                    direction,
                )
                .with_properties(relationship_spec_properties(spec)?),
            )
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Appends a relationship disconnect mutation described by ``spec``.
    fn disconnect_relationship(&mut self, spec: &Bound<'_, PyDict>) -> PyResult<()> {
        let source = relationship_spec_endpoint(spec, "source", true)?;
        let target = relationship_spec_endpoint(spec, "target", true)?;
        let direction = parse_direction(&relationship_spec_string(spec, "direction")?)?;
        self.inner
            .disconnect_relationship(&RelationshipDisconnectSpec::new(
                source,
                target,
                relationship_spec_string(spec, "rel_type")?,
                direction,
                relationship_spec_string(spec, "rel_variable")?,
            ))
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Appends a batched relationship mutation clause described by ``spec``.
    fn relationship_batch(&mut self, spec: &Bound<'_, PyDict>) -> PyResult<()> {
        let source = relationship_spec_endpoint(spec, "source", true)?;
        let target = relationship_spec_endpoint(spec, "target", false)?;
        let direction = parse_direction(&relationship_spec_string(spec, "direction")?)?;
        let rel_type = relationship_spec_string(spec, "rel_type")?;
        let batch_spec = match relationship_spec_optional_string(spec, "rel_variable")? {
            Some(rel_var) => {
                RelationshipBatchSpec::new_disconnect(source, target, rel_type, direction, rel_var)
            }
            None => RelationshipBatchSpec::new_connect(source, target, rel_type, direction),
        }
        .with_properties(relationship_spec_properties(spec)?)
        .with_batch_param(
            relationship_spec_optional_string(spec, "batch_param")?
                .unwrap_or_else(|| "targets".to_string()),
        )
        .with_row_alias(
            relationship_spec_optional_string(spec, "row_alias")?
                .unwrap_or_else(|| "target_key".to_string()),
        );
        self.inner
            .relationship_batch(&batch_spec)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Appends a select-in loading relationship projection described by ``spec``.
    fn selectin_relationship(&mut self, spec: &Bound<'_, PyDict>) -> PyResult<()> {
        const ALLOWED_KEYS: &[&str] = &[
            "source_variable",
            "source_labels",
            "source_key",
            "source_key_alias",
            "keys_param",
            "rel_type",
            "direction",
            "rel_variable",
            "target_variable",
            "target_labels",
            "target_columns",
            "edge_columns",
            "target_element_id_alias",
            "target_labels_alias",
            "edge_element_id_alias",
        ];
        for key in spec.keys() {
            let key_str: String = if let Ok(s) = key.cast::<PyString>() {
                py_string_to_rust(s, "SelectInLoadSpec key")?
            } else {
                return Err(make_voyager_err(
                    voyager_ogm::ErrorCode::InvalidSpec,
                    "SelectInLoadSpec keys must be strings",
                ));
            };
            if !ALLOWED_KEYS.contains(&key_str.as_str()) {
                return Err(make_voyager_err(
                    voyager_ogm::ErrorCode::InvalidSpec,
                    format!("Unknown key '{key_str}' in SelectInLoadSpec"),
                ));
            }
        }
        let direction = parse_direction(&selectin_spec_string(spec, "direction")?)?;
        let parsed = SelectInLoadSpec::new(
            selectin_spec_string(spec, "source_variable")?,
            selectin_spec_strings(spec, "source_labels")?,
            selectin_spec_string(spec, "source_key")?,
            selectin_spec_string(spec, "rel_type")?,
            direction,
            selectin_spec_string(spec, "target_variable")?,
            selectin_spec_strings(spec, "target_labels")?,
        )
        .with_source_key_alias(selectin_spec_string(spec, "source_key_alias")?)
        .with_keys_param(selectin_spec_string(spec, "keys_param")?)
        .with_rel_variable(selectin_spec_string(spec, "rel_variable")?)
        .with_target_columns(selectin_spec_columns(spec, "target_columns", true)?)
        .with_edge_columns(selectin_spec_columns(spec, "edge_columns", false)?)
        .with_target_element_id_alias(selectin_spec_optional_string(
            spec,
            "target_element_id_alias",
        )?)
        .with_target_labels_alias(selectin_spec_optional_string(spec, "target_labels_alias")?)
        .with_edge_element_id_alias(selectin_spec_optional_string(
            spec,
            "edge_element_id_alias",
        )?);
        self.inner
            .selectin_relationship(&parsed)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Adds an ON CREATE SET assignment.
    fn on_create_set(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.on_create_set(var, prop, lit);
        Ok(())
    }

    /// Adds an ON MATCH SET assignment.
    fn on_match_set(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.on_match_set(var, prop, lit);
        Ok(())
    }

    /// Adds a property assignment for both ON CREATE and ON MATCH.
    fn on_create_and_match_set(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.on_create_and_match_set(var, prop, lit);
        Ok(())
    }

    /// Records a MERGE key equality used for predicate folding.
    fn fold_merge_eq(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] variable: String,
        #[pyo3(from_py_with = extract_query_string)] property: String,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(value)?;
        self.inner
            .fold_merge_eq(&variable, &property, lit)
            .map_err(errors::core_err_to_py)
    }

    /// Adds a SET assignment for one property.
    fn set_property(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.set_property(var, prop, lit);
        Ok(())
    }

    /// Adds a MERGE SET assignment for a map of properties.
    fn set_merge(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        val: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let lit = py_to_literal(val)?;
        self.inner.set_merge(var, lit);
        Ok(())
    }

    /// Adds a DELETE clause for the target variables.
    fn delete(&mut self, #[pyo3(from_py_with = extract_query_string_list)] targets: Vec<String>) {
        self.inner.delete(targets);
    }

    /// Adds a DETACH DELETE clause for the target variables.
    fn detach_delete(
        &mut self,
        #[pyo3(from_py_with = extract_query_string_list)] targets: Vec<String>,
    ) {
        self.inner.detach_delete(targets);
    }

    /// Adds an UNWIND clause expanding a parameter or value into an alias.
    fn unwind(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] param_name: String,
        #[pyo3(from_py_with = extract_query_string)] alias: String,
    ) -> PyResult<()> {
        self.inner.unwind_param(param_name, alias);
        self.take_builder_error()
    }

    /// Adds a LOAD CSV clause for ``url``.
    #[pyo3(signature = (url, with_headers=true, alias="row".to_string()))]
    fn load_csv(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] url: String,
        with_headers: bool,
        #[pyo3(from_py_with = extract_query_string)] alias: String,
    ) -> PyResult<()> {
        self.inner.load_csv(url, with_headers, alias);
        self.take_builder_error()
    }

    /// Removes one property from a variable or entity.
    fn remove_property(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
    ) {
        self.inner.remove_property(var, prop);
    }

    /// Adds a property projection for one WITH or RETURN item.
    #[pyo3(signature = (var, prop, alias=None))]
    fn field(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        #[pyo3(from_py_with = extract_query_optional_string)] alias: Option<String>,
    ) {
        self.inner.field(var, prop, alias);
    }

    /// Adds an aggregate projection over one property.
    #[pyo3(signature = (var, prop, func, alias=None))]
    fn aggregate(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        #[pyo3(from_py_with = extract_query_string)] func: String,
        #[pyo3(from_py_with = extract_query_optional_string)] alias: Option<String>,
    ) -> PyResult<()> {
        let agg = parse_aggregation_func(&func)?;
        if prop == "*" || prop.is_empty() {
            let expr = self.inner.ident(var);
            self.inner.select_aggregate(expr, agg, alias);
        } else {
            self.inner.select_property_aggregate(var, prop, agg, alias);
        }
        Ok(())
    }

    /// Adds an aggregate projection over an arbitrary expression.
    #[pyo3(signature = (expr, func, alias=None))]
    fn aggregate_expr(
        &mut self,
        expr: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_string)] func: String,
        #[pyo3(from_py_with = extract_query_optional_string)] alias: Option<String>,
    ) -> PyResult<()> {
        let agg = parse_aggregation_func(&func)?;
        let expression = py_to_node_handle(&mut self.inner, expr)?;
        self.inner.select_aggregate(expression, agg, alias);
        Ok(())
    }

    /// Adds an ORDER BY item over a property.
    fn order_by(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] var: String,
        #[pyo3(from_py_with = extract_query_string)] prop: String,
        ascending: bool,
    ) {
        if ascending {
            self.inner.order_by_asc(var, prop);
        } else {
            self.inner.order_by_desc(var, prop);
        }
    }

    /// Adds an ORDER BY item over an arbitrary expression.
    fn order_by_expr(&mut self, expr: &Bound<'_, PyAny>, ascending: bool) -> PyResult<()> {
        let h = py_to_node_handle(&mut self.inner, expr)?;
        self.inner.order_by(h, ascending);
        Ok(())
    }

    /// Enables DISTINCT on the current projection.
    fn distinct(&mut self) {
        self.inner.distinct(true);
    }

    /// Sets a literal LIMIT row count.
    fn limit(&mut self, limit: u64) {
        self.inner.limit(limit);
    }

    /// Sets LIMIT from a named parameter.
    fn limit_param(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] name: String,
    ) -> PyResult<()> {
        let name = strip_leading_dollar(name);
        if name.is_empty() {
            return Err(PyValueError::new_err(
                "Pagination parameter name must be a non-empty string",
            ));
        }
        self.inner.limit_param(name);
        Ok(())
    }

    /// Sets a literal SKIP row count.
    fn skip(&mut self, skip: u64) {
        self.inner.skip(skip);
    }

    /// Sets SKIP from a named parameter.
    fn skip_param(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] name: String,
    ) -> PyResult<()> {
        let name = strip_leading_dollar(name);
        if name.is_empty() {
            return Err(PyValueError::new_err(
                "Pagination parameter name must be a non-empty string",
            ));
        }
        self.inner.skip_param(name);
        Ok(())
    }

    /// Sets a literal OFFSET row count.
    fn offset(&mut self, offset: u64) {
        self.inner.offset(offset);
    }

    /// Sets OFFSET from a named parameter.
    fn offset_param(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] name: String,
    ) -> PyResult<()> {
        let name = strip_leading_dollar(name);
        if name.is_empty() {
            return Err(PyValueError::new_err(
                "Pagination parameter name must be a non-empty string",
            ));
        }
        self.inner.offset_param(name);
        Ok(())
    }

    /// Adds a linear LET variable assignment.
    fn let_(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] variable: String,
        expr: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let h = py_to_node_handle(&mut self.inner, expr)?;
        self.inner.let_(variable, h);
        self.take_builder_error()
    }

    /// Adds a linear FILTER predicate.
    fn filter_(&mut self, predicate: &Bound<'_, PyAny>) -> PyResult<()> {
        let h = py_to_node_handle(&mut self.inner, predicate)?;
        self.inner.filter_(h);
        self.take_builder_error()
    }

    /// Alias for ``filter_`` adding a linear FILTER predicate.
    fn linear_filter(&mut self, predicate: &Bound<'_, PyAny>) -> PyResult<()> {
        self.filter_(predicate)
    }

    /// Records a procedure call.
    ///
    /// Keyword arguments are appended after the positional ones in Python
    /// keyword order. A hash map would make the parameter numbering, and with it
    /// the compiled parameter map, depend on hash iteration order.
    #[pyo3(signature = (procedure_name, args=vec![], kwargs=None))]
    fn call_procedure(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] procedure_name: String,
        args: Vec<Bound<'_, PyAny>>,
        kwargs: Option<Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let keyword_count = kwargs.as_ref().map_or(0, |kwargs| kwargs.len());
        let mut arg_handles = Vec::with_capacity(args.len() + keyword_count);
        for arg in args {
            let lit = py_to_literal(&arg)?;
            let h = self.inner.literal(lit);
            arg_handles.push(h);
        }
        if let Some(kwargs) = kwargs {
            for (_key, value) in kwargs.iter() {
                let lit = py_to_literal(&value)?;
                let h = self.inner.literal(lit);
                arg_handles.push(h);
            }
        }
        self.inner.call_procedure(procedure_name, arg_handles);
        Ok(())
    }

    /// Sets the YIELD items for a procedure call.
    fn yield_items(
        &mut self,
        #[pyo3(from_py_with = extract_query_string_list)] items: Vec<String>,
    ) {
        self.inner.yield_items(items);
    }

    /// Appends an anonymous `CALL [(imports)] { ... } [IN TRANSACTIONS [OF n ROWS]]`
    /// clause.
    ///
    /// The body is a complete query built in its own builder, so it may read
    /// only the names listed in `import_vars`. `batch_size` is only valid with
    /// `in_transactions` and must be a positive integer that fits in a signed
    /// 64-bit integer; a boolean, zero, a negative value or a larger integer
    /// raises `INVALID_CLAUSE`.
    #[pyo3(signature = (subquery, import_vars=vec![], in_transactions=false, batch_size=None))]
    fn call_subquery(
        &mut self,
        subquery: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_query_string_list)] import_vars: Vec<String>,
        in_transactions: bool,
        batch_size: Option<Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let batch_size = match batch_size {
            Some(value) => {
                if value.is_instance_of::<PyBool>() {
                    return Err(make_voyager_err(
                        voyager_ogm::ErrorCode::InvalidClause,
                        "batch_size must be a positive integer, not a boolean".to_string(),
                    ));
                }
                let size: i64 = value.extract().map_err(|_| {
                    make_voyager_err(
                        voyager_ogm::ErrorCode::InvalidClause,
                        "batch_size must be a positive integer that fits in a signed 64-bit integer"
                            .to_string(),
                    )
                })?;
                if size <= 0 {
                    return Err(make_voyager_err(
                        voyager_ogm::ErrorCode::InvalidClause,
                        "IN TRANSACTIONS batch size must be a positive integer".to_string(),
                    ));
                }
                Some(size as u64)
            }
            None => None,
        };
        let sub = build_subquery_from_py(&mut self.inner, subquery, 0, &SpecPath::fluent())?;
        if in_transactions {
            self.inner
                .call_subquery_in_transactions_handle(sub, import_vars, batch_size);
        } else {
            if batch_size.is_some() {
                return Err(make_voyager_err(
                    voyager_ogm::ErrorCode::InvalidClause,
                    "batch_size is only valid for CALL { ... } IN TRANSACTIONS; drop batch_size or set in_transactions=true".to_string(),
                ));
            }
            self.inner.call_subquery_handle(sub, import_vars);
        }
        self.take_builder_error()
    }

    /// Adds a cross-dialect full-text search procedure call and YIELD clause.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (dialect, is_relationship, target_name, falkordb_target, query_string, properties=vec![], yield_node="node".to_string(), yield_score="score".to_string()))]
    fn fulltext_search(
        &mut self,
        #[pyo3(from_py_with = extract_query_string)] dialect: String,
        is_relationship: bool,
        #[pyo3(from_py_with = extract_query_string)] target_name: String,
        #[pyo3(from_py_with = extract_query_string)] falkordb_target: String,
        #[pyo3(from_py_with = extract_query_string)] query_string: String,
        #[pyo3(from_py_with = extract_query_string_list)] properties: Vec<String>,
        #[pyo3(from_py_with = extract_query_string)] yield_node: String,
        #[pyo3(from_py_with = extract_query_string)] yield_score: String,
    ) -> PyResult<()> {
        let d = DdlDialect::parse_str(&dialect).unwrap_or(DdlDialect::Cypher);
        self.inner.fulltext_search(
            d,
            is_relationship,
            &target_name,
            &falkordb_target,
            &query_string,
            &properties,
            Some(&yield_node),
            Some(&yield_score),
        );
        Ok(())
    }

    /// Serialises this builder into a Query Spec v1 dictionary.
    ///
    /// Equivalent constructs compile from the returned document exactly like the
    /// fluent query. A construct Query Spec cannot express raises `VoyagerError`
    /// with code `UNSUPPORTED_FEATURE` naming it. A literal map whose only key is
    /// the reserved `$voyager_float` key (whatever its value, including nested
    /// inside a list or map) raises `VoyagerInputValueError` with code
    /// `INVALID_INPUT` naming the key.
    fn to_spec_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let (arena, root) = self
            .inner
            .clone()
            .try_build()
            .map_err(errors::core_err_to_py)?;
        let spec = spec_from_ast(&arena, root).map_err(map_spec_export_error)?;
        spec_value_to_py(py, &spec)
    }

    /// Compiles this builder and returns a mapping with ``statement`` and ``parameters``.
    #[pyo3(signature = (dialect="cypher", graph_name=None, optimize=true, optimization_level="standard", engine=None, engine_version=None))]
    fn compile(
        &self,
        dialect: &str,
        graph_name: Option<String>,
        optimize: bool,
        optimization_level: &str,
        engine: Option<&str>,
        engine_version: Option<&str>,
    ) -> PyResult<Py<PyDict>> {
        Python::attach(|py| {
            let parsed_dialect: Dialect = dialect.parse().map_err(errors::core_err_to_py)?;
            let parsed_engine = match engine {
                Some(name) => {
                    Some(EngineTarget::parse(name, None).map_err(errors::core_err_to_py)?)
                }
                None => None,
            };

            let parsed_level = errors::optimization_level_from_python(optimization_level)?;
            let opt_level = if optimize {
                parsed_level
            } else {
                OptimizationLevel::None
            };
            let mut options = CompileOptions::default().with_optimization_level(opt_level);
            if let Some(graph_name) = graph_name {
                options = options.with_graph_name(graph_name);
            }
            if let Some(engine) = parsed_engine {
                options = options.with_engine(engine);
            }
            if let Some(version) = engine_version {
                options = options.with_engine_version(version);
            }

            let compiled = match voyager_ogm::compile(&self.inner, parsed_dialect.clone(), &options)
            {
                Ok(compiled) => compiled,
                Err(e) => {
                    for warning in
                        parsed_dialect.warnings_for_path_mode(self.inner.get_path_mode().as_deref())
                    {
                        errors::emit_user_warning(py, &warning)?;
                    }
                    return Err(errors::core_err_to_py(e));
                }
            };

            for warning in &compiled.warnings {
                errors::emit_user_warning(py, warning)?;
            }

            compiled_query_to_py_dict(py, &compiled).map(Bound::unbind)
        })
    }

    /// Reports whether an engine guard would refuse this builder before compiling.
    ///
    /// Uses the same dialect, optimization settings and engine name as `compile`
    /// but emits no statement text and no Python warnings, so callers can decide
    /// which engine to compile with in a single real compile.
    #[pyo3(signature = (dialect="cypher", graph_name=None, optimize=true, optimization_level="standard", engine=None, engine_version=None))]
    fn engine_guard_refuses(
        &self,
        dialect: &str,
        graph_name: Option<String>,
        optimize: bool,
        optimization_level: &str,
        engine: Option<&str>,
        engine_version: Option<&str>,
    ) -> PyResult<bool> {
        let parsed_dialect: Dialect = dialect.parse().map_err(errors::core_err_to_py)?;
        let parsed_engine = match engine {
            Some(name) => Some(EngineTarget::parse(name, None).map_err(errors::core_err_to_py)?),
            None => None,
        };
        let parsed_level = errors::optimization_level_from_python(optimization_level)?;
        let opt_level = if optimize {
            parsed_level
        } else {
            OptimizationLevel::None
        };
        let mut options = CompileOptions::default().with_optimization_level(opt_level);
        if let Some(graph_name) = graph_name {
            options = options.with_graph_name(graph_name);
        }
        if let Some(engine) = parsed_engine {
            options = options.with_engine(engine);
        }
        if let Some(version) = engine_version {
            options = options.with_engine_version(version);
        }
        Ok(voyager_ogm::engine_guard_refuses(
            &self.inner,
            &parsed_dialect,
            &options,
        ))
    }

    /// Extracts native graph topology (nodes and edges) directly from the AST arena.
    fn extract_topology<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let (arena, root) = self
            .inner
            .clone()
            .try_build()
            .map_err(errors::core_err_to_py)?;
        let topology = GraphTopology::from_arena(&arena, Some(root));
        topology_to_py_dict(&topology, py)
    }

    /// Validates the query AST against the schema registry.
    #[pyo3(signature = (registry=None))]
    fn validate<'py>(
        &self,
        registry: Option<&PyNativeSchemaRegistry>,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let (arena, root) = self
            .inner
            .clone()
            .try_build()
            .map_err(errors::core_err_to_py)?;
        let topology = GraphTopology::from_arena(&arena, Some(root));
        let reg = match registry {
            Some(r) => r.registry(),
            None => global_schema_registry(),
        };
        let report = reg.validate_topology(&topology);
        conformance_report_to_py_dict(&report, py)
    }
}

/// In-memory representation backing a [`PyArrowStream`].
///
/// A stream is either `Rows` XOR `Arrow`: OLTP `execute()` keeps decoded
/// [`ResultValue`] rows and never builds a `RecordBatch`, while
/// `execute_to_arrow()` builds canonical Arrow directly and retains no rows.
#[derive(Clone)]
enum StreamBacking {
    Arrow {
        batch: arrow_array::RecordBatch,
        bolt_rows: Option<Arc<Vec<Vec<voyager_drivers::BoltValue>>>>,
        result_rows: Option<Arc<Vec<Vec<voyager_drivers::ResultValue>>>>,
        row_offset: usize,
    },
    Rows {
        columns: Arc<[String]>,
        rows: Arc<Vec<Vec<voyager_drivers::ResultValue>>>,
        column_hints: Arc<[voyager_drivers::value::arrow::ColumnHint]>,
        row_offset: usize,
        row_len: usize,
        /// Canonical Arrow batch built at most once, only if the caller asks for
        /// `.to_arrow()` / `.to_polars()` / `__arrow_c_stream__` on a row result.
        materialized: Arc<OnceLock<arrow_array::RecordBatch>>,
    },
}

/// Zero-copy Arrow Stream implementing the Python Arrow PyCapsule Protocol (`__arrow_c_stream__`).
#[pyclass(name = "ArrowStream", from_py_object)]
#[derive(Clone)]
pub struct PyArrowStream {
    backing: StreamBacking,
    consumed: Arc<AtomicBool>,
}

impl PyArrowStream {
    /// Creates a new `PyArrowStream` wrapping an Arrow `RecordBatch`.
    pub fn from_batch(batch: arrow_array::RecordBatch) -> Self {
        Self {
            backing: StreamBacking::Arrow {
                batch,
                bolt_rows: None,
                result_rows: None,
                row_offset: 0,
            },
            consumed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a `PyArrowStream` preserving raw Bolt records for nested `Session.execute()` fidelity.
    pub fn from_batch_with_bolt(
        batch: arrow_array::RecordBatch,
        bolt_rows: Option<Arc<Vec<Vec<voyager_drivers::BoltValue>>>>,
    ) -> Self {
        Self {
            backing: StreamBacking::Arrow {
                batch,
                bolt_rows,
                result_rows: None,
                row_offset: 0,
            },
            consumed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a `PyArrowStream` preserving pre-converted `ResultValue` and/or `BoltValue` rows.
    pub fn from_batch_with_rows(
        batch: arrow_array::RecordBatch,
        bolt_rows: Option<Arc<Vec<Vec<voyager_drivers::BoltValue>>>>,
        result_rows: Option<Arc<Vec<Vec<voyager_drivers::ResultValue>>>>,
    ) -> Self {
        Self {
            backing: StreamBacking::Arrow {
                batch,
                bolt_rows,
                result_rows,
                row_offset: 0,
            },
            consumed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a row-backed `PyArrowStream` that builds Arrow only on demand.
    pub fn from_rows(
        columns: Vec<String>,
        rows: Arc<Vec<Vec<voyager_drivers::ResultValue>>>,
        column_hints: Vec<voyager_drivers::value::arrow::ColumnHint>,
    ) -> Self {
        let row_len = rows.len();
        Self {
            backing: StreamBacking::Rows {
                columns: Arc::from(columns),
                rows,
                column_hints: Arc::from(column_hints),
                row_offset: 0,
                row_len,
                materialized: Arc::new(OnceLock::new()),
            },
            consumed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a row-backed `PyArrowStream` directly from a streaming [`voyager_drivers::ResultChunk`].
    pub fn from_result_chunk(chunk: voyager_drivers::ResultChunk) -> Self {
        let row_len = chunk.rows.len();
        Self {
            backing: StreamBacking::Rows {
                columns: chunk.columns,
                rows: Arc::new(chunk.rows),
                column_hints: chunk.column_hints,
                row_offset: 0,
                row_len,
                materialized: Arc::new(OnceLock::new()),
            },
            consumed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the canonical Arrow batch, materializing a row-backed stream at most once.
    ///
    /// Arrow construction runs with the GIL detached because it is pure Rust work.
    fn batch_for_export(&self, py: Python<'_>) -> PyResult<arrow_array::RecordBatch> {
        match &self.backing {
            StreamBacking::Arrow { batch, .. } => Ok(batch.clone()),
            StreamBacking::Rows {
                columns,
                rows,
                column_hints,
                row_offset,
                row_len,
                materialized,
            } => {
                if let Some(batch) = materialized.get() {
                    return Ok(batch.clone());
                }
                let window = &rows[*row_offset..*row_offset + *row_len];
                let batch = py
                    .detach(|| {
                        voyager_drivers::value::arrow::values_to_record_batch_with_hints(
                            columns,
                            window,
                            column_hints,
                        )
                    })
                    .map_err(errors::net_err_to_py)?;
                let _ = materialized.set(batch.clone());
                Ok(batch)
            }
        }
    }
}

#[pymethods]
impl PyArrowStream {
    /// Number of rows in the batch.
    #[getter]
    fn num_rows(&self) -> usize {
        match &self.backing {
            StreamBacking::Arrow { batch, .. } => batch.num_rows(),
            StreamBacking::Rows { row_len, .. } => *row_len,
        }
    }

    /// Number of columns in the batch.
    #[getter]
    fn num_columns(&self) -> usize {
        match &self.backing {
            StreamBacking::Arrow { batch, .. } => batch.num_columns(),
            StreamBacking::Rows { columns, .. } => columns.len(),
        }
    }

    /// Ordered list of column names from the Arrow batch schema or row buffer.
    #[getter]
    fn columns(&self) -> Vec<String> {
        match &self.backing {
            StreamBacking::Arrow { batch, .. } => batch
                .schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect(),
            StreamBacking::Rows { columns, .. } => columns.to_vec(),
        }
    }

    /// Returns whether this stream has already been consumed via `__arrow_c_stream__`.
    #[getter]
    fn is_consumed(&self) -> bool {
        self.consumed.load(Ordering::SeqCst)
    }

    /// Diagnostic hook: `"rows"` or `"arrow"` for the active backing.
    #[getter]
    fn _backing(&self) -> &'static str {
        match &self.backing {
            StreamBacking::Arrow { .. } => "arrow",
            StreamBacking::Rows { .. } => "rows",
        }
    }

    /// Diagnostic hook: whether a row-backed stream has already materialized Arrow.
    #[getter]
    fn _arrow_materialized(&self) -> bool {
        match &self.backing {
            StreamBacking::Arrow { .. } => true,
            StreamBacking::Rows { materialized, .. } => materialized.get().is_some(),
        }
    }

    /// Official Python Arrow PyCapsule Protocol for zero-copy streaming into Polars / PyArrow.
    #[pyo3(signature = (requested_schema=None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
        let _ = requested_schema;
        if self.consumed.swap(true, Ordering::SeqCst) {
            return Err(PyRuntimeError::new_err(
                "ArrowArrayStream has already been consumed: the Apache Arrow C Data Interface specification enforces single-pass stream consumption.",
            ));
        }
        let batch = self.batch_for_export(py)?;
        let ffi_stream = voyager_ogm::arrow::export_batch_to_c_stream(batch);
        pyo3::types::PyCapsule::new_with_value(py, ffi_stream, c"arrow_array_stream")
    }

    /// Exports rows as a list of Python dictionaries.
    fn to_dicts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        match &self.backing {
            StreamBacking::Arrow {
                batch,
                bolt_rows,
                result_rows,
                row_offset,
            } => record_batch_to_py_dicts(
                batch,
                &[],
                bolt_rows.as_deref().map(Vec::as_slice),
                result_rows.as_deref().map(Vec::as_slice),
                *row_offset,
                py,
            ),
            StreamBacking::Rows {
                columns,
                rows,
                row_offset,
                row_len,
                ..
            } => result_rows_to_py_dicts(columns, &rows[*row_offset..*row_offset + *row_len], py),
        }
    }

    /// Slices the result into chunked PyArrowStreams of `batch_size` rows each.
    ///
    /// Row-backed streams only clone `Arc`s and adjust offsets, so chunking an
    /// OLTP result builds no Arrow batch.
    #[pyo3(signature = (batch_size=10_000))]
    fn iter_batches(&self, batch_size: usize) -> PyResult<Vec<PyArrowStream>> {
        let chunk_size = batch_size.max(1);
        let num_rows = self.num_rows();
        let mut chunks = Vec::new();
        let mut offset = 0;
        while offset < num_rows {
            let length = chunk_size.min(num_rows - offset);
            let backing = match &self.backing {
                StreamBacking::Arrow {
                    batch,
                    bolt_rows,
                    result_rows,
                    row_offset,
                } => StreamBacking::Arrow {
                    batch: batch.slice(offset, length),
                    bolt_rows: bolt_rows.clone(),
                    result_rows: result_rows.clone(),
                    row_offset: *row_offset + offset,
                },
                StreamBacking::Rows {
                    columns,
                    rows,
                    column_hints,
                    row_offset,
                    ..
                } => StreamBacking::Rows {
                    columns: columns.clone(),
                    rows: rows.clone(),
                    column_hints: column_hints.clone(),
                    row_offset: *row_offset + offset,
                    row_len: length,
                    materialized: Arc::new(OnceLock::new()),
                },
            };
            chunks.push(PyArrowStream {
                backing,
                consumed: Arc::new(AtomicBool::new(false)),
            });
            offset += length;
        }
        Ok(chunks)
    }
}

/// Generates a synthetic Arrow RecordBatch stream for microbenchmarks.
#[pyfunction]
fn generate_synthetic_stream(count: usize) -> PyResult<PyArrowStream> {
    let batch = voyager_ogm::arrow::GraphBatchBuilder::generate_synthetic_nodes(count);
    Ok(PyArrowStream::from_batch(batch))
}

/// Compiles a query spec dictionary directly into a target dialect query with parameters in a single FFI call.
///
/// The spec must be a Query Spec v1 object (`spec_version: 1`). Any malformed
/// structure raises `VoyagerError` with `code == "INVALID_SPEC"`; the JSON
/// Pointer to the offending element is available as `err.path` and also appears
/// in the message (for example `/matches/0/paths/1/2`). In an expression
/// position every array must be a tagged expression: bare or untagged arrays
/// (an empty array, a non-string first element, or an unknown tag) are rejected,
/// so a literal list is written as `["lit", [...]]` and a list of expressions as
/// `["list", [...]]`. A `where` array whose first element is a string is one
/// expression, while an array whose first element is an array or object is a
/// list of predicates. Node and edge path steps accept an optional properties
/// object (the 4th node item and the 7th edge item) whose values are
/// expressions; omitted, `null` and `{}` mean no properties. Error messages use
/// JSON type names (`string`, `number`, `array`, ...) rather than Python type
/// reprs. `engine` and `engine_version` select the engine profile and server
/// version for engine-specific compile guards (for example `engine="falkordb"`
/// with `engine_version="6.0.4"`); leaving them unset keeps dialect emission
/// unchanged.
#[pyfunction]
#[pyo3(signature = (spec, dialect="cypher", graph_name=None, optimize=true, optimization_level="standard", use_cache=true, **kwargs))]
fn compile_query_from_spec(
    spec: &Bound<'_, PyAny>,
    dialect: &str,
    graph_name: Option<String>,
    optimize: bool,
    optimization_level: &str,
    use_cache: bool,
    kwargs: Option<Bound<'_, PyDict>>,
) -> PyResult<Py<PyDict>> {
    let mut engine: Option<String> = None;
    let mut engine_version: Option<String> = None;
    if let Some(dict) = kwargs {
        for (key, value) in dict.iter() {
            match key.extract::<&str>()? {
                "engine" => engine = value.extract::<Option<String>>()?,
                "engine_version" => engine_version = value.extract::<Option<String>>()?,
                other => {
                    return Err(PyTypeError::new_err(format!(
                        "compile_query_from_spec() got an unexpected keyword argument '{other}'"
                    )));
                }
            }
        }
    }
    let spec = py_spec_to_json_value(spec)?;
    errors::optimization_level_from_python(optimization_level)?;
    let parsed_engine = match engine.as_deref() {
        Some(name) => Some(EngineTarget::parse(name, None).map_err(errors::core_err_to_py)?),
        None => None,
    };
    let options = voyager_ogm::spec::SpecCompileOptions::new()
        .with_graph_name(graph_name)
        .with_optimize(optimize)
        .with_optimization_level(optimization_level)
        .with_use_cache(use_cache)
        .with_engine(parsed_engine)
        .with_engine_version(engine_version);
    let result = voyager_ogm::spec::compile(&spec, dialect, &options).map_err(spec_error_to_py)?;
    Python::attach(|py| {
        for warning in &result.warnings {
            emit_user_warning(py, warning)?;
        }
        compiled_query_to_py_dict(py, &result.compiled).map(Bound::unbind)
    })
}

/// Returns whether a dialect name parses as a Cypher-family dialect.
#[pyfunction]
fn dialect_is_cypher_family(dialect: &str) -> bool {
    dialect
        .parse::<Dialect>()
        .is_ok_and(|parsed| parsed.is_cypher_family())
}

/// Returns whether a dialect name parses as the FalkorDB dialect.
#[pyfunction]
fn dialect_is_falkordb(dialect: &str) -> bool {
    matches!(dialect.parse::<Dialect>(), Ok(Dialect::FalkorDb))
}

/// Returns telemetry metrics for the global compiled query cache.
#[pyfunction]
fn get_query_cache_stats<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
    let m = voyager_ogm::global_query_cache().metrics();
    let dict = PyDict::new(py);
    dict.set_item("hits", m.hits)?;
    dict.set_item("misses", m.misses)?;
    dict.set_item("len", m.len)?;
    dict.set_item("capacity", m.capacity)?;
    dict.set_item("evictions", m.evictions)?;
    dict.set_item("hit_ratio", m.hit_ratio())?;
    Ok(dict)
}

/// Clears all entries from the global compiled query cache.
#[pyfunction]
fn clear_query_cache() {
    voyager_ogm::global_query_cache().clear();
}

/// Returns the native Voyager OGM engine version string.
#[pyfunction]
fn version() -> &'static str {
    voyager_ogm::VERSION
}

/// Returns the shared SQL/PGQ guidance for a PostgreSQL server without SQL/PGQ support.
#[pyfunction]
fn pgq_unavailable_guidance(server_version: Option<String>) -> String {
    voyager_drivers::introspect::pgq_unavailable_guidance(server_version.as_deref())
}

/// Native In-Memory Unit of Work for dirty entity state management.
#[pyclass(name = "NativeUnitOfWork")]
pub struct PyUnitOfWork {
    inner: voyager_ogm::transaction::UnitOfWork,
}

#[pymethods]
impl PyUnitOfWork {
    #[new]
    fn new() -> Self {
        Self {
            inner: voyager_ogm::transaction::UnitOfWork::new(),
        }
    }

    /// Number of tracked dirty entities.
    #[getter]
    fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether no entities are tracked as dirty.
    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Clears all tracked dirty entity state.
    fn clear(&mut self) {
        self.inner.clear();
    }
}

/// Native in-memory Unit of Work scope with savepoints and dirty-state rollback.
#[pyclass(name = "NativeUnitOfWorkScope")]
pub struct PyUnitOfWorkScope {
    inner: voyager_ogm::transaction::Transaction,
    uow: voyager_ogm::transaction::UnitOfWork,
    arena: voyager_ogm::ast::QueryAstArena,
}

#[pymethods]
impl PyUnitOfWorkScope {
    #[new]
    fn new(id: u64) -> Self {
        let uow = voyager_ogm::transaction::UnitOfWork::new();
        let arena = voyager_ogm::ast::QueryAstArena::new();
        let inner = voyager_ogm::transaction::Transaction::new(id, &uow, &arena);
        Self { inner, uow, arena }
    }

    /// Unique unit-of-work scope identifier.
    #[getter]
    fn id(&self) -> u64 {
        self.inner.id()
    }

    /// Lifecycle state (``ACTIVE``, ``COMMITTED`` or ``ROLLED_BACK``).
    #[getter]
    fn state(&self) -> String {
        match self.inner.state() {
            voyager_ogm::transaction::TransactionState::Active => "ACTIVE".into(),
            voyager_ogm::transaction::TransactionState::Committed => "COMMITTED".into(),
            voyager_ogm::transaction::TransactionState::RolledBack => "ROLLED_BACK".into(),
        }
    }

    /// Whether the unit of work is still active.
    #[getter]
    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    /// Creates a named savepoint in the scope.
    fn savepoint(&mut self, name: String) -> PyResult<()> {
        self.inner
            .savepoint(name, &self.uow, &self.arena)
            .map_err(errors::core_err_to_py)
    }

    /// Rolls back dirty in-memory state to a named savepoint.
    fn rollback_to_savepoint(&mut self, name: String) -> PyResult<()> {
        self.inner
            .rollback_to_savepoint(&name, &mut self.uow, &mut self.arena)
            .map_err(errors::core_err_to_py)
    }

    /// Releases a named savepoint without rolling back.
    fn release_savepoint(&mut self, name: String) -> PyResult<()> {
        self.inner
            .release_savepoint(&name)
            .map_err(errors::core_err_to_py)
    }

    /// Commits the unit-of-work scope.
    fn commit(&mut self) -> PyResult<()> {
        self.inner
            .commit(&mut self.uow)
            .map_err(errors::core_err_to_py)
    }

    /// Rolls back the unit-of-work scope to its opening state.
    fn rollback(&mut self) -> PyResult<()> {
        self.inner
            .rollback(&mut self.uow, &mut self.arena)
            .map_err(errors::core_err_to_py)
    }
}

/// Compiles a high-speed bulk create Cypher/GQL query: `UNWIND $batch AS row CREATE ...`.
///
/// `labels` accepts either one label string or the full declared label list. The
/// keyword alias `label` is accepted for callers that used the old parameter name.
#[pyfunction]
#[pyo3(signature = (labels=None, properties=None, batch_param="batch".to_string(), row_alias="row".to_string(), dialect="cypher".to_string(), graph_name=None, *, label=None))]
fn compile_bulk_create<'py>(
    labels: Option<Bound<'py, PyAny>>,
    #[pyo3(from_py_with = extract_query_optional_string_list)] properties: Option<Vec<String>>,
    #[pyo3(from_py_with = extract_query_string)] batch_param: String,
    #[pyo3(from_py_with = extract_query_string)] row_alias: String,
    #[pyo3(from_py_with = extract_query_string)] dialect: String,
    #[pyo3(from_py_with = extract_query_optional_string)] graph_name: Option<String>,
    label: Option<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyDict>> {
    let labels = labels.or(label).ok_or_else(|| {
        PyTypeError::new_err("compile_bulk_create() missing required argument: 'labels'")
    })?;
    let py = labels.py();
    let properties = properties.ok_or_else(|| {
        PyTypeError::new_err("compile_bulk_create() missing required argument: 'properties'")
    })?;
    let label_strings = extract_bulk_labels(&labels)?;
    let label_refs: Vec<&str> = label_strings.iter().map(String::as_str).collect();
    let prop_refs: Vec<&str> = properties.iter().map(|s| s.as_str()).collect();
    let compiled = voyager_ogm::bulk::compile_bulk_create_with_graph(
        &label_refs,
        &prop_refs,
        &batch_param,
        &row_alias,
        &dialect,
        graph_name.as_deref(),
    )
    .map_err(errors::core_err_to_py)?;

    let dict = PyDict::new(py);
    dict.set_item("statement", compiled.statement)?;
    let params_dict = PyDict::new(py);
    for (k, v) in compiled.parameters {
        params_dict.set_item(k, literal_to_py(&v, py)?)?;
    }
    dict.set_item("parameters", params_dict)?;
    Ok(dict)
}

/// Compiles a high-speed bulk upsert / MERGE Cypher/GQL query: `UNWIND $batch AS row MERGE ...`.
#[pyfunction]
#[pyo3(signature = (label, key_property, properties, batch_param="batch".to_string(), row_alias="row".to_string(), dialect="cypher".to_string(), graph_name=None))]
fn compile_bulk_merge<'py>(
    #[pyo3(from_py_with = extract_query_string)] label: String,
    #[pyo3(from_py_with = extract_query_string)] key_property: String,
    properties: Bound<'py, PyAny>,
    #[pyo3(from_py_with = extract_query_string)] batch_param: String,
    #[pyo3(from_py_with = extract_query_string)] row_alias: String,
    #[pyo3(from_py_with = extract_query_string)] dialect: String,
    #[pyo3(from_py_with = extract_query_optional_string)] graph_name: Option<String>,
) -> PyResult<Bound<'py, PyDict>> {
    let py = properties.py();
    let prop_strings: Vec<String> = extract_utf8_string_list(&properties, "Bulk property")?;
    let prop_refs: Vec<&str> = prop_strings.iter().map(|s| s.as_str()).collect();
    let compiled = voyager_ogm::bulk::compile_bulk_merge_with_graph(
        &label,
        &key_property,
        &prop_refs,
        &batch_param,
        &row_alias,
        &dialect,
        graph_name.as_deref(),
    )
    .map_err(errors::core_err_to_py)?;

    let dict = PyDict::new(py);
    dict.set_item("statement", compiled.statement)?;
    let params_dict = PyDict::new(py);
    for (k, v) in compiled.parameters {
        params_dict.set_item(k, literal_to_py(&v, py)?)?;
    }
    dict.set_item("parameters", params_dict)?;
    Ok(dict)
}

/// Compiles a bulk upsert with properties that are assigned only on creation.
#[pyfunction]
#[pyo3(signature = (label, key_property, properties, create_only_properties, dialect="cypher".to_string(), graph_name=None))]
fn compile_bulk_merge_create_only<'py>(
    py: Python<'py>,
    #[pyo3(from_py_with = extract_query_string)] label: String,
    #[pyo3(from_py_with = extract_query_string)] key_property: String,
    #[pyo3(from_py_with = extract_query_string_list)] properties: Vec<String>,
    #[pyo3(from_py_with = extract_query_string_list)] create_only_properties: Vec<String>,
    #[pyo3(from_py_with = extract_query_string)] dialect: String,
    #[pyo3(from_py_with = extract_query_optional_string)] graph_name: Option<String>,
) -> PyResult<Bound<'py, PyDict>> {
    let prop_refs: Vec<&str> = properties.iter().map(|s| s.as_str()).collect();
    let create_only_refs: Vec<&str> = create_only_properties.iter().map(|s| s.as_str()).collect();
    let compiled = voyager_ogm::bulk::compile_bulk_merge_split(
        &voyager_ogm::bulk::BulkMergeConfig::new(&label, &key_property, &prop_refs, &dialect)
            .with_create_only_properties(&create_only_refs)
            .with_graph_name(graph_name.as_deref()),
    )
    .map_err(errors::core_err_to_py)?;

    let dict = PyDict::new(py);
    dict.set_item("statement", compiled.statement)?;
    let params_dict = PyDict::new(py);
    for (k, v) in compiled.parameters {
        params_dict.set_item(k, literal_to_py(&v, py)?)?;
    }
    dict.set_item("parameters", params_dict)?;
    Ok(dict)
}

/// Compiles a bulk upsert with create-only fields and additional create-only labels.
///
/// Uses the fixed `batch`/`row` names the ingestion plans emit. `extra_labels` are
/// added only when the node is created.
#[pyfunction]
#[pyo3(signature = (label, key_property, properties, create_only_properties, extra_labels, dialect="cypher".to_string(), graph_name=None))]
fn compile_bulk_merge_labels<'py>(
    #[pyo3(from_py_with = extract_query_string)] label: String,
    #[pyo3(from_py_with = extract_query_string)] key_property: String,
    properties: Bound<'py, PyAny>,
    #[pyo3(from_py_with = extract_query_string_list)] create_only_properties: Vec<String>,
    #[pyo3(from_py_with = extract_query_string_list)] extra_labels: Vec<String>,
    #[pyo3(from_py_with = extract_query_string)] dialect: String,
    #[pyo3(from_py_with = extract_query_optional_string)] graph_name: Option<String>,
) -> PyResult<Bound<'py, PyDict>> {
    let py = properties.py();
    let prop_strings: Vec<String> = extract_utf8_string_list(&properties, "Bulk property")?;
    let prop_refs: Vec<&str> = prop_strings.iter().map(|s| s.as_str()).collect();
    let create_only_refs: Vec<&str> = create_only_properties.iter().map(|s| s.as_str()).collect();
    let extra_label_refs: Vec<&str> = extra_labels.iter().map(String::as_str).collect();
    let compiled = voyager_ogm::bulk::compile_bulk_merge_split(
        &voyager_ogm::bulk::BulkMergeConfig::new(&label, &key_property, &prop_refs, &dialect)
            .with_create_only_properties(&create_only_refs)
            .with_extra_labels(&extra_label_refs)
            .with_graph_name(graph_name.as_deref()),
    )
    .map_err(errors::core_err_to_py)?;

    let dict = PyDict::new(py);
    dict.set_item("statement", compiled.statement)?;
    let params_dict = PyDict::new(py);
    for (k, v) in compiled.parameters {
        params_dict.set_item(k, literal_to_py(&v, py)?)?;
    }
    dict.set_item("parameters", params_dict)?;
    Ok(dict)
}

/// Compiles a high-speed bulk relationship creation query.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (rel_type, properties, from_label, from_key, to_label, to_key, batch_param="batch".to_string(), row_alias="row".to_string(), dialect="cypher".to_string(), graph_name=None))]
fn compile_bulk_create_rel<'py>(
    py: Python<'py>,
    #[pyo3(from_py_with = extract_query_string)] rel_type: String,
    #[pyo3(from_py_with = extract_query_string_list)] properties: Vec<String>,
    #[pyo3(from_py_with = extract_query_string)] from_label: String,
    #[pyo3(from_py_with = extract_query_string)] from_key: String,
    #[pyo3(from_py_with = extract_query_string)] to_label: String,
    #[pyo3(from_py_with = extract_query_string)] to_key: String,
    #[pyo3(from_py_with = extract_query_string)] batch_param: String,
    #[pyo3(from_py_with = extract_query_string)] row_alias: String,
    #[pyo3(from_py_with = extract_query_string)] dialect: String,
    #[pyo3(from_py_with = extract_query_optional_string)] graph_name: Option<String>,
) -> PyResult<Bound<'py, PyDict>> {
    let prop_refs: Vec<&str> = properties.iter().map(|s| s.as_str()).collect();
    let config = voyager_ogm::bulk::BulkRelConfig::new(
        &rel_type,
        &from_label,
        &from_key,
        &to_label,
        &to_key,
        &dialect,
    )
    .with_properties(&prop_refs)
    .with_batch_param(&batch_param)
    .with_row_alias(&row_alias)
    .with_graph_name(graph_name.as_deref());
    let compiled = voyager_ogm::bulk::compile_bulk_create_rel_with_config(&config)
        .map_err(errors::core_err_to_py)?;

    let dict = PyDict::new(py);
    dict.set_item("statement", compiled.statement)?;
    let params_dict = PyDict::new(py);
    for (k, v) in compiled.parameters {
        params_dict.set_item(k, literal_to_py(&v, py)?)?;
    }
    dict.set_item("parameters", params_dict)?;
    Ok(dict)
}

/// Converts a Python Query Spec value into `serde_json::Value`.
///
/// Tuples and lists both become JSON arrays. Dicts keep their insertion order
/// (the workspace enables `serde_json`'s `preserve_order` feature, and pattern
/// property order decides parameter numbering). A non-string key is encoded
/// with [`voyager_ogm::spec::encode_non_string_key`] so the Rust consumer can
/// report the original JSON type at the containing object, exactly as the
/// Python-only consumer did.
fn py_spec_to_json_value(val: &Bound<'_, PyAny>) -> PyResult<serde_json::Value> {
    py_spec_to_json_value_depth(val, 0)
}

/// Encodes a Python float for Query Spec JSON.
///
/// JSON has no non-finite numbers, so `inf`, `-inf` and `nan` travel as a
/// one-key sentinel object that the Rust spec importer turns back into an
/// `f64`. The engines then receive a real non-finite float instead of NULL.
fn json_value_for_float(value: f64) -> serde_json::Value {
    if let Some(number) = serde_json::Number::from_f64(value) {
        return serde_json::Value::Number(number);
    }
    let token = if value.is_nan() {
        "NaN"
    } else if value.is_sign_negative() {
        "-Infinity"
    } else {
        "Infinity"
    };
    let mut members = serde_json::Map::new();
    members.insert(
        "$voyager_float".to_string(),
        serde_json::Value::String(token.to_string()),
    );
    serde_json::Value::Object(members)
}

fn py_spec_to_json_value_depth(
    val: &Bound<'_, PyAny>,
    depth: usize,
) -> PyResult<serde_json::Value> {
    if depth > MAX_SPEC_JSON_DEPTH {
        return Err(make_voyager_err(
            voyager_ogm::ErrorCode::RecursionDepthExceeded,
            format!(
                "Maximum AST expression recursion depth exceeded ({MAX_SPEC_JSON_DEPTH}). Query Spec is too deeply nested or self-referencing."
            ),
        ));
    }
    if val.is_none() {
        Ok(serde_json::Value::Null)
    } else if let Ok(b) = val.cast::<PyBool>() {
        Ok(serde_json::Value::Bool(b.is_true()))
    } else if let Ok(i) = val.cast::<PyInt>() {
        let text = i
            .str()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "<integer>".to_string());
        let val_i: i64 = i.extract().map_err(|_| {
            make_voyager_err(
                voyager_ogm::ErrorCode::InvalidSpec,
                format!(
                    "Integer literal {text} is outside the signed 64-bit range accepted by Query Spec; use a float or a Decimal if the value does not fit"
                ),
            )
        })?;
        Ok(serde_json::Value::Number(val_i.into()))
    } else if let Ok(f) = val.cast::<PyFloat>() {
        Ok(json_value_for_float(f.value()))
    } else if let Ok(s) = val.cast::<PyString>() {
        Ok(serde_json::Value::String(py_string_to_rust(
            s,
            "Query Spec string",
        )?))
    } else if let Ok(list) = val.cast::<PyList>() {
        let mut items = Vec::with_capacity(list.len());
        for item in list {
            items.push(py_spec_to_json_value_depth(&item, depth + 1)?);
        }
        Ok(serde_json::Value::Array(items))
    } else if let Ok(tuple) = val.cast::<PyTuple>() {
        let mut items = Vec::with_capacity(tuple.len());
        for item in tuple {
            items.push(py_spec_to_json_value_depth(&item, depth + 1)?);
        }
        Ok(serde_json::Value::Array(items))
    } else if let Ok(dict) = val.cast::<PyDict>() {
        let mut map = serde_json::Map::with_capacity(dict.len());
        for (k, v) in dict {
            let key = if let Ok(s) = k.cast::<PyString>() {
                py_string_to_rust(s, "Query Spec key")?
            } else {
                voyager_ogm::spec::encode_non_string_key(json_type_name(&k))
            };
            map.insert(key, py_spec_to_json_value_depth(&v, depth + 1)?);
        }
        Ok(serde_json::Value::Object(map))
    } else if val.hasattr("to_spec_dict")? {
        // A Query, NativeQueryBuilder or Expression object in a nested spec
        // position: serialise it through its own Query Spec representation so
        // the Rust consumer sees a plain JSON document.
        let spec = val.call_method0("to_spec_dict")?;
        py_spec_to_json_value_depth(&spec, depth + 1)
    } else if val.hasattr("isoformat")? {
        let iso: String = val.call_method0("isoformat")?.extract()?;
        Ok(serde_json::Value::String(iso))
    } else if val.hasattr("hex")? && val.hasattr("urn")? {
        let s: String = val.str()?.extract()?;
        Ok(serde_json::Value::String(s))
    } else if val.get_type().name()? == "Decimal" {
        if let Ok(f) = val
            .call_method0("__float__")
            .and_then(|v| v.extract::<f64>())
        {
            Ok(json_value_for_float(f))
        } else {
            let s: String = val.str()?.extract()?;
            Ok(serde_json::Value::String(s))
        }
    } else if val.hasattr("to_cypher_dict")? {
        let cypher_dict = val.call_method0("to_cypher_dict")?;
        py_spec_to_json_value_depth(&cypher_dict, depth + 1)
    } else {
        let s: String = val.str()?.extract()?;
        Ok(serde_json::Value::String(s))
    }
}

/// Inspects the typed [`ParamValue`] representations produced for a Python parameter dict (for testing).
#[pyfunction]
#[pyo3(signature = (params=None))]
fn inspect_native_params(params: Option<Bound<'_, PyDict>>) -> PyResult<String> {
    let converted = py_dict_to_params(params)?;
    let deterministic: std::collections::BTreeMap<String, voyager_drivers::ParamValue> =
        converted.into_iter().collect();
    serde_json::to_string(&deterministic)
        .map_err(|e| PyValueError::new_err(format!("JSON serialization failed: {e}")))
}

/// Inspects the native wire encoding produced for a dialect, statement, and parameter dict (for diagnostics).
#[pyfunction]
#[pyo3(signature = (dialect, statement, params=None, bolt_major=5))]
fn inspect_native_wire(
    dialect: &str,
    statement: &str,
    params: Option<Bound<'_, PyDict>>,
    bolt_major: u8,
) -> PyResult<String> {
    let converted = py_dict_to_params(params)?;
    let norm = dialect.trim().to_ascii_lowercase();
    let payload = match norm.as_str() {
        "neo4j" | "memgraph" | "bolt" | "cypher" | "cypher_25" => {
            let mut values = serde_json::Map::new();
            let mut sorted: Vec<_> = converted.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in sorted {
                let encoded =
                    match voyager_drivers::bolt::packstream::param_to_bolt_value(v, bolt_major) {
                        Ok(bv) => format!("{bv:?}"),
                        Err(err) => format!("ERR: {err}"),
                    };
                values.insert(k.clone(), serde_json::Value::String(encoded));
            }
            serde_json::json!({
                "protocol": "bolt",
                "bolt_major": bolt_major,
                "values": values,
            })
        }
        "postgres" | "postgres_pgq" | "postgres19" | "postgresql19" | "pg19" | "sql_pgq"
        | "age" => {
            match voyager_drivers::postgres::prepare_postgres_statement(statement, &converted) {
                Ok(prepared) => {
                    let values: Vec<serde_json::Value> = prepared
                        .parameter_values
                        .iter()
                        .map(|opt| match opt {
                            None => serde_json::Value::Null,
                            Some(bytes) => {
                                let s = String::from_utf8_lossy(bytes);
                                if s.len() > 256 {
                                    // Truncate on a char boundary so multi-byte UTF-8 never panics.
                                    let mut preview = String::new();
                                    for ch in s.chars() {
                                        if preview.len() + ch.len_utf8() > 256 {
                                            break;
                                        }
                                        preview.push(ch);
                                    }
                                    serde_json::Value::String(format!(
                                        "{preview}... ({} bytes)",
                                        bytes.len()
                                    ))
                                } else {
                                    serde_json::Value::String(s.into_owned())
                                }
                            }
                        })
                        .collect();
                    serde_json::json!({
                        "protocol": "postgres",
                        "statement": prepared.statement,
                        "oids": prepared.parameter_oids,
                        "values": values,
                    })
                }
                Err(err) => serde_json::json!({
                    "protocol": "postgres",
                    "error": err.to_string(),
                }),
            }
        }
        "falkordb" | "redis" => {
            match voyager_drivers::redis::format_cypher_with_params(statement, &converted) {
                Ok(cypher) => serde_json::json!({
                    "protocol": "resp",
                    "cypher": cypher,
                }),
                Err(err) => serde_json::json!({
                    "protocol": "resp",
                    "error": err.to_string(),
                }),
            }
        }
        other => {
            return Err(PyValueError::new_err(format!(
                "Unsupported dialect for wire inspection: {other}"
            )));
        }
    };
    serde_json::to_string(&payload)
        .map_err(|e| PyValueError::new_err(format!("JSON serialization failed: {e}")))
}

fn fmt_opt_str(v: Option<&str>) -> String {
    match v {
        Some(s) => format!("{s:?}"),
        None => "None".to_string(),
    }
}

fn fmt_opt_u64(v: Option<u64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "None".to_string(),
    }
}

/// Server product, version, and negotiated wire protocol metadata.
#[pyclass(name = "ServerInfo", frozen, from_py_object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyServerInfo {
    /// Detected server product name (for example ``"Neo4j"`` or ``"PostgreSQL"``).
    #[pyo3(get)]
    product: Option<String>,
    /// Reported server version string.
    #[pyo3(get)]
    version: Option<String>,
    /// FalkorDB graph module version when reported separately from the Redis version.
    #[pyo3(get)]
    module_version: Option<String>,
    /// Negotiated wire protocol version string.
    #[pyo3(get)]
    protocol_version: Option<String>,
    /// Server agent string reported during the handshake, when available.
    #[pyo3(get)]
    agent: Option<String>,
}

impl From<voyager_drivers::ServerInfo> for PyServerInfo {
    fn from(info: voyager_drivers::ServerInfo) -> Self {
        Self {
            product: info.product,
            version: info.version,
            module_version: info.module_version,
            protocol_version: info.protocol_version,
            agent: info.agent,
        }
    }
}

#[pymethods]
impl PyServerInfo {
    #[new]
    #[pyo3(signature = (product=None, version=None, protocol_version=None, agent=None, module_version=None))]
    fn new(
        product: Option<String>,
        version: Option<String>,
        protocol_version: Option<String>,
        agent: Option<String>,
        module_version: Option<String>,
    ) -> Self {
        Self {
            product,
            version,
            module_version,
            protocol_version,
            agent,
        }
    }

    /// Returns a dictionary representation of the server metadata.
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("product", &self.product)?;
        dict.set_item("version", &self.version)?;
        if self.module_version.is_some() {
            dict.set_item("module_version", &self.module_version)?;
        }
        dict.set_item("protocol_version", &self.protocol_version)?;
        dict.set_item("agent", &self.agent)?;
        Ok(dict)
    }

    fn __eq__(&self, other: &Self) -> bool {
        self == other
    }

    fn __repr__(&self) -> String {
        let module_version = self
            .module_version
            .as_deref()
            .map(|value| format!(", module_version={}", fmt_opt_str(Some(value))))
            .unwrap_or_default();
        format!(
            "ServerInfo(product={}, version={}{}, protocol_version={}, agent={})",
            fmt_opt_str(self.product.as_deref()),
            fmt_opt_str(self.version.as_deref()),
            module_version,
            fmt_opt_str(self.protocol_version.as_deref()),
            fmt_opt_str(self.agent.as_deref()),
        )
    }
}

/// Source query position attached to a server notification or notice.
#[pyclass(name = "NotificationPosition", frozen, from_py_object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyNotificationPosition {
    /// Byte offset of the source position, when reported.
    #[pyo3(get)]
    offset: Option<u64>,
    /// One-based source line, when reported.
    #[pyo3(get)]
    line: Option<u64>,
    /// One-based source column, when reported.
    #[pyo3(get)]
    column: Option<u64>,
}

impl From<voyager_drivers::NotificationPosition> for PyNotificationPosition {
    fn from(pos: voyager_drivers::NotificationPosition) -> Self {
        Self {
            offset: pos.offset,
            line: pos.line,
            column: pos.column,
        }
    }
}

#[pymethods]
impl PyNotificationPosition {
    #[new]
    #[pyo3(signature = (offset=None, line=None, column=None))]
    fn new(offset: Option<u64>, line: Option<u64>, column: Option<u64>) -> Self {
        Self {
            offset,
            line,
            column,
        }
    }

    /// Returns a dictionary representation of the source position.
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("offset", self.offset)?;
        dict.set_item("line", self.line)?;
        dict.set_item("column", self.column)?;
        Ok(dict)
    }

    fn __eq__(&self, other: &Self) -> bool {
        self == other
    }

    fn __repr__(&self) -> String {
        format!(
            "NotificationPosition(offset={}, line={}, column={})",
            fmt_opt_u64(self.offset),
            fmt_opt_u64(self.line),
            fmt_opt_u64(self.column),
        )
    }
}

/// Non-fatal query notification, GQL status notice, or PostgreSQL `NOTICE`.
#[pyclass(name = "QueryNotification", frozen, from_py_object)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyQueryNotification {
    /// Notification or status code.
    #[pyo3(get)]
    code: String,
    /// Human-readable notification title.
    #[pyo3(get)]
    title: String,
    /// Human-readable notification description.
    #[pyo3(get)]
    description: String,
    /// Severity label such as ``"WARNING"`` or ``"INFORMATION"``.
    #[pyo3(get)]
    severity: String,
    /// Source query position, when reported.
    #[pyo3(get)]
    position: Option<PyNotificationPosition>,
    /// Optional notification category (for example ``"PERFORMANCE"``).
    #[pyo3(get)]
    category: Option<String>,
    /// Optional GQL status code.
    #[pyo3(get)]
    gql_status: Option<String>,
}

impl From<voyager_drivers::QueryNotification> for PyQueryNotification {
    fn from(notif: voyager_drivers::QueryNotification) -> Self {
        Self {
            code: notif.code,
            title: notif.title,
            description: notif.description,
            severity: notif.severity,
            position: notif.position.map(PyNotificationPosition::from),
            category: notif.category,
            gql_status: notif.gql_status,
        }
    }
}

#[pymethods]
impl PyQueryNotification {
    #[new]
    #[pyo3(signature = (code="", title="", description="", severity="", position=None, category=None, gql_status=None))]
    fn new(
        code: &str,
        title: &str,
        description: &str,
        severity: &str,
        position: Option<PyNotificationPosition>,
        category: Option<String>,
        gql_status: Option<String>,
    ) -> Self {
        Self {
            code: code.to_string(),
            title: title.to_string(),
            description: description.to_string(),
            severity: severity.to_string(),
            position,
            category,
            gql_status,
        }
    }

    /// Returns a dictionary representation of the notification.
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("code", &self.code)?;
        dict.set_item("title", &self.title)?;
        dict.set_item("description", &self.description)?;
        dict.set_item("severity", &self.severity)?;
        match &self.position {
            Some(pos) => dict.set_item("position", pos.to_dict(py)?)?,
            None => dict.set_item("position", py.None())?,
        }
        dict.set_item("category", &self.category)?;
        dict.set_item("gql_status", &self.gql_status)?;
        Ok(dict)
    }

    fn __eq__(&self, other: &Self) -> bool {
        self == other
    }

    fn __repr__(&self) -> String {
        format!(
            "QueryNotification(code={:?}, title={:?}, severity={:?})",
            self.code, self.title, self.severity
        )
    }
}

/// Native query result containing columnar Apache Arrow record batch and execution summary counters.
#[pyclass(name = "NativeQueryResult", from_py_object)]
#[derive(Clone)]
pub struct PyNativeQueryResult {
    stream: PyArrowStream,
    columns: Vec<String>,
    summary: voyager_drivers::QuerySummary,
    age_columns: Vec<bool>,
    last_bookmark: Option<String>,
}

#[pymethods]
impl PyNativeQueryResult {
    /// Ordered list of projected return column names.
    #[getter]
    fn columns(&self) -> Vec<String> {
        self.columns.clone()
    }

    /// Number of rows in the result batch.
    #[getter]
    fn num_rows(&self) -> usize {
        self.stream.num_rows()
    }

    /// Number of columns in the result batch.
    #[getter]
    fn num_columns(&self) -> usize {
        self.stream.num_columns()
    }

    /// Returns whether this stream has already been consumed.
    #[getter]
    fn is_consumed(&self) -> bool {
        self.stream.is_consumed()
    }

    /// Number of graph nodes created by the query.
    #[getter]
    fn nodes_created(&self) -> u64 {
        self.summary.nodes_created
    }

    /// Number of graph nodes deleted by the query.
    #[getter]
    fn nodes_deleted(&self) -> u64 {
        self.summary.nodes_deleted
    }

    /// Number of graph relationships created by the query.
    #[getter]
    fn relationships_created(&self) -> u64 {
        self.summary.relationships_created
    }

    /// Number of graph relationships deleted by the query.
    #[getter]
    fn relationships_deleted(&self) -> u64 {
        self.summary.relationships_deleted
    }

    /// Number of properties set or updated on nodes/relationships.
    #[getter]
    fn properties_set(&self) -> u64 {
        self.summary.properties_set
    }

    /// Total server-side execution duration in milliseconds.
    #[getter]
    fn execution_time_ms(&self) -> u64 {
        self.summary.execution_time_ms
    }

    /// Returns whether any server notification or notice was attached to this result.
    #[getter]
    fn has_notifications(&self) -> bool {
        !self.summary.notifications.is_empty()
    }

    /// Non-fatal server notifications, GQL status notices, or PostgreSQL notices.
    #[getter]
    fn notifications(&self) -> Vec<PyQueryNotification> {
        self.summary
            .notifications
            .iter()
            .cloned()
            .map(PyQueryNotification::from)
            .collect()
    }

    /// Whether any projected column is Apache AGE `agtype` and needs decoding.
    #[getter]
    fn has_age_columns(&self) -> bool {
        self.age_columns.iter().any(|is_age| *is_age)
    }

    /// Most recent causal consistency bookmark returned by the server, if any.
    #[getter]
    fn last_bookmark(&self) -> Option<String> {
        self.last_bookmark.clone()
    }

    /// Access to the underlying ArrowStream.
    #[getter]
    fn stream(&self) -> PyArrowStream {
        self.stream.clone()
    }

    /// Official Python Arrow PyCapsule Protocol for zero-copy streaming into Polars / PyArrow.
    #[pyo3(signature = (requested_schema=None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
        self.stream.__arrow_c_stream__(py, requested_schema)
    }

    /// Exports rows as a list of Python dictionaries.
    fn to_dicts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        self.stream.to_dicts(py)
    }

    /// Access to result records as a list of Python dictionaries.
    #[getter]
    fn records<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        self.to_dicts(py)
    }

    /// Access to this result's execution summary metrics.
    #[getter]
    fn summary(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }
}

fn empty_batch_for_columns(columns: &[String]) -> arrow_array::RecordBatch {
    if columns.is_empty() {
        return arrow_array::RecordBatch::new_empty(std::sync::Arc::new(
            arrow_schema::Schema::empty(),
        ));
    }
    let fields: Vec<arrow_schema::Field> = columns
        .iter()
        .map(|name| arrow_schema::Field::new(name, arrow_schema::DataType::Utf8, true))
        .collect();
    arrow_array::RecordBatch::new_empty(std::sync::Arc::new(arrow_schema::Schema::new(fields)))
}

/// Wraps a row-only [`voyager_drivers::QueryResult`] into a lazy PyO3 result.
///
/// The returned stream keeps decoded `ResultValue` rows and builds Arrow only
/// when the caller explicitly exports it, so OLTP `execute()` never constructs
/// an untransported `RecordBatch`.
fn query_result_to_py(query_result: voyager_drivers::QueryResult) -> PyResult<PyNativeQueryResult> {
    if query_result.result_rows.is_none() && !query_result.batches.is_empty() {
        // A backend without a `Rows` override (for example the in-process mock)
        // returns Arrow batches from `execute_with_mode`; keep them as-is.
        return query_result_to_py_arrow(query_result);
    }
    let columns = query_result.columns.clone();
    let summary = query_result.summary.clone();
    let age_columns = query_result.age_columns.clone();
    let last_bookmark = query_result.last_bookmark.clone();
    let rows = query_result.result_rows.unwrap_or_default();
    let column_hints = query_result.column_hints;

    Ok(PyNativeQueryResult {
        stream: PyArrowStream::from_rows(columns.clone(), rows, column_hints),
        columns,
        summary,
        age_columns,
        last_bookmark,
    })
}

/// Wraps a canonical Arrow [`voyager_drivers::QueryResult`] into a PyO3 result.
///
/// Used by `execute_arrow()` paths: no `result_rows`/`bolt_rows` are retained.
fn query_result_to_py_arrow(
    query_result: voyager_drivers::QueryResult,
) -> PyResult<PyNativeQueryResult> {
    let columns = query_result.columns.clone();
    let summary = query_result.summary.clone();
    let age_columns = query_result.age_columns.clone();
    let last_bookmark = query_result.last_bookmark.clone();
    let batch = query_result
        .into_single_batch()
        .map_err(errors::net_err_to_py)?
        .unwrap_or_else(|| empty_batch_for_columns(&columns));

    Ok(PyNativeQueryResult {
        stream: PyArrowStream::from_batch(batch),
        columns,
        summary,
        age_columns,
        last_bookmark,
    })
}

use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

static RUNTIME_PID: AtomicU32 = AtomicU32::new(0);
static ACTIVE_RUNTIME: parking_lot::RwLock<Option<Arc<tokio::runtime::Runtime>>> =
    parking_lot::RwLock::new(None);

/// Returns a shared `Arc<tokio::runtime::Runtime>` guaranteed healthy for the current OS process.
///
/// In multi-process async web environments (`gunicorn -w 4 -k uvicorn.workers.UvicornWorker`),
/// worker processes are spawned via Unix `os.fork()`. Forking copies address space but terminates
/// all background OS worker threads and epoll/IOCP event loop state.
///
/// This accessor compares the stored process PID against `std::process::id()`.
/// If a fork is detected, it cleanly creates a fresh multi-threaded Tokio runtime for the child.
pub fn get_tokio_runtime() -> Arc<tokio::runtime::Runtime> {
    let current_pid = std::process::id();
    let stored_pid = RUNTIME_PID.load(AtomicOrdering::Acquire);

    if stored_pid == current_pid
        && let Some(ref rt) = *ACTIVE_RUNTIME.read()
    {
        return rt.clone();
    }

    let mut guard = ACTIVE_RUNTIME.write();
    let stored_pid = RUNTIME_PID.load(AtomicOrdering::Acquire);
    if stored_pid == current_pid
        && let Some(ref rt) = *guard
    {
        return rt.clone();
    }

    let new_rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to initialize fork-safe Tokio runtime for Voyager native client"),
    );

    if let Some(old_rt) = guard.take() {
        // After os.fork(), the parent's worker/blocking threads do not exist in
        // the child; dropping the old Runtime would block forever waiting on them.
        std::mem::forget(old_rt);
    }
    *guard = Some(new_rt.clone());
    RUNTIME_PID.store(current_pid, AtomicOrdering::Release);
    new_rt
}

struct VoyagerTokioRuntime;

tokio::task_local! {
    static VOYAGER_TASK_LOCALS: std::cell::OnceCell<pyo3_async_runtimes::TaskLocals>;
}

impl pyo3_async_runtimes::generic::Runtime for VoyagerTokioRuntime {
    type JoinError = tokio::task::JoinError;
    type JoinHandle = tokio::task::JoinHandle<()>;

    fn spawn<F>(fut: F) -> Self::JoinHandle
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        get_tokio_runtime().spawn(fut)
    }

    fn spawn_blocking<F>(f: F) -> Self::JoinHandle
    where
        F: FnOnce() + Send + 'static,
    {
        get_tokio_runtime().spawn_blocking(f)
    }
}

impl pyo3_async_runtimes::generic::ContextExt for VoyagerTokioRuntime {
    fn scope<F, R>(
        locals: pyo3_async_runtimes::TaskLocals,
        fut: F,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = R> + Send>>
    where
        F: std::future::Future<Output = R> + Send + 'static,
    {
        let cell = std::cell::OnceCell::new();
        let _ = cell.set(locals);
        Box::pin(VOYAGER_TASK_LOCALS.scope(cell, fut))
    }

    fn get_task_locals() -> Option<pyo3_async_runtimes::TaskLocals> {
        VOYAGER_TASK_LOCALS
            .try_with(|c| c.get().cloned())
            .unwrap_or_default()
    }
}

fn tokio_future_into_py<'py, F, T>(py: Python<'py>, fut: F) -> PyResult<Bound<'py, PyAny>>
where
    F: std::future::Future<Output = PyResult<T>> + Send + 'static,
    T: for<'a> pyo3::IntoPyObject<'a> + Send + 'static,
{
    pyo3_async_runtimes::generic::future_into_py::<VoyagerTokioRuntime, _, _>(py, fut)
}

/// Returns the process ID of the active Tokio runtime for fork-safety diagnostics.
#[pyfunction]
fn get_runtime_pid() -> u32 {
    let _ = get_tokio_runtime();
    RUNTIME_PID.load(AtomicOrdering::Acquire)
}

fn ensure_same_process(creator_pid: u32, handle_name: &str) -> PyResult<()> {
    let current_pid = std::process::id();
    if creator_pid != current_pid {
        return Err(make_voyager_err(
            voyager_ogm::ErrorCode::ForkedProcessHandle,
            format!(
                "{handle_name} cannot be used in a forked child process (created in PID {creator_pid}, used in PID {current_pid}); create a new Session or NativeClient in the child process"
            ),
        ));
    }
    Ok(())
}

/// Native asynchronous Rust network client managing connection pooling and wire protocols.
#[pyclass(name = "NativeClient")]
pub struct PyNativeClient {
    client: voyager_drivers::NativeClient,
    creator_pid: u32,
    read_only: bool,
}

struct NativeClientBuild {
    uri: String,
    min_idle: usize,
    max_size: usize,
    age: bool,
    test_on_acquire: bool,
    test_on_idle_after: Option<f64>,
    acquire_timeout: Option<f64>,
    read_only: bool,
    graph_name: Option<String>,
}

impl NativeClientBuild {
    fn build(self) -> PyResult<PyNativeClient> {
        let test_on_idle_after = match self.test_on_idle_after {
            Some(secs) if secs.is_finite() && secs >= 0.0 => {
                Some(std::time::Duration::from_secs_f64(secs))
            }
            Some(_) => {
                return Err(PyValueError::new_err(
                    "test_on_idle_after must be a non-negative finite number of seconds or None",
                ));
            }
            None => None,
        };
        let mut pool_config = voyager_drivers::PoolConfig::new()
            .with_min_idle(self.min_idle)
            .with_max_size(self.max_size)
            .with_test_on_acquire(self.test_on_acquire)
            .with_test_on_idle_after(test_on_idle_after);
        if let Some(secs) = self.acquire_timeout {
            if secs.is_finite() && secs >= 0.0 {
                pool_config.acquire_timeout = std::time::Duration::from_secs_f64(secs);
            } else {
                return Err(PyValueError::new_err(
                    "acquire_timeout must be a non-negative finite number of seconds or None",
                ));
            }
        }
        let mut connect_options = voyager_drivers::ConnectOptions::new()
            .with_age(self.age)
            .with_read_only(self.read_only);
        if let Some(graph_name) = self
            .graph_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let parsed = voyager_drivers::ParsedUri::parse(&self.uri).map_err(net_err_to_py)?;
            if parsed.protocol == voyager_drivers::DatabaseProtocol::Redis {
                connect_options.database = Some(graph_name.to_string());
            }
        }
        let client = voyager_drivers::NativeClient::new_with_options(
            &self.uri,
            Some(pool_config),
            connect_options,
        )
        .map_err(net_err_to_py)?;
        Ok(PyNativeClient {
            client,
            creator_pid: std::process::id(),
            read_only: self.read_only,
        })
    }
}

#[pymethods]
impl PyNativeClient {
    /// Creates a new `NativeClient` connecting to the given URI with connection pooling.
    ///
    /// TLS is chosen by the URI: `bolt+s://`, `rediss://`, PostgreSQL `?sslmode=...`, with
    /// `tls_ca_file` / `sslrootcert`, `tls_cert_file` / `sslcert`, `tls_key_file` / `sslkey`
    /// and `tls_server_name` parameters.
    ///
    /// `age=True` runs Apache AGE setup on every PostgreSQL connection even when the URI
    /// does not name AGE, so a Session can select AGE through its dialect or graph name.
    #[new]
    #[pyo3(signature = (uri, min_idle=1, max_size=10, age=false, test_on_acquire=false, test_on_idle_after=Some(30.0), acquire_timeout=None))]
    fn new(
        uri: &str,
        min_idle: usize,
        max_size: usize,
        age: bool,
        test_on_acquire: bool,
        test_on_idle_after: Option<f64>,
        acquire_timeout: Option<f64>,
    ) -> PyResult<Self> {
        NativeClientBuild {
            uri: uri.to_string(),
            min_idle,
            max_size,
            age,
            test_on_acquire,
            test_on_idle_after,
            acquire_timeout,
            read_only: false,
            graph_name: None,
        }
        .build()
    }

    /// Creates a new `NativeClient` targeting an explicit FalkorDB/Redis graph key.
    ///
    /// On FalkorDB/Redis URIs, `graph_name` selects the graph key and overrides the URI
    /// path or `?graph=`; it is ignored for other protocols.
    #[staticmethod]
    #[pyo3(signature = (uri, graph_name, min_idle=1, max_size=10, age=false, acquire_timeout=None))]
    fn connect_with_graph_name(
        uri: &str,
        graph_name: String,
        min_idle: usize,
        max_size: usize,
        age: bool,
        acquire_timeout: Option<f64>,
    ) -> PyResult<Self> {
        NativeClientBuild {
            uri: uri.to_string(),
            min_idle,
            max_size,
            age,
            test_on_acquire: false,
            test_on_idle_after: Some(30.0),
            acquire_timeout,
            read_only: false,
            graph_name: Some(graph_name),
        }
        .build()
    }

    /// Creates a `NativeClient` with wire-level read-only enforcement on every connection.
    ///
    /// On a product that does not positively enforce Bolt read mode (FalkorDB over
    /// Bolt and any unrecognised or missing product), statements, streams and
    /// transactions reject mutations client-side with `READ_ONLY_VIOLATION`.
    #[staticmethod]
    #[pyo3(signature = (uri, max_size=10, age=false, acquire_timeout=None, graph_name=None))]
    fn connect_read_only(
        uri: &str,
        max_size: usize,
        age: bool,
        acquire_timeout: Option<f64>,
        graph_name: Option<String>,
    ) -> PyResult<Self> {
        NativeClientBuild {
            uri: uri.to_string(),
            min_idle: 1,
            max_size,
            age,
            test_on_acquire: false,
            test_on_idle_after: Some(30.0),
            acquire_timeout,
            read_only: true,
            graph_name,
        }
        .build()
    }

    /// Returns whether the client was constructed with wire-level read-only enforcement.
    #[getter]
    fn read_only(&self) -> bool {
        self.read_only
    }

    /// Returns the target connection URI.
    #[getter]
    fn uri(&self) -> &str {
        self.client.uri()
    }

    /// Returns the active database protocol name.
    #[getter]
    fn protocol(&self) -> String {
        self.client.protocol().to_string()
    }

    /// Synchronously returns the negotiated wire protocol version (e.g. `"5.4"` for Bolt), if any.
    fn protocol_version_sync(&self, py: Python<'_>) -> PyResult<Option<String>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        py.detach(|| get_tokio_runtime().block_on(async move { client.protocol_version().await }))
            .map_err(net_err_to_py)
    }

    /// Synchronously returns server product, version, and negotiated wire protocol metadata.
    fn server_info_sync(&self, py: Python<'_>) -> PyResult<PyServerInfo> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        py.detach(|| get_tokio_runtime().block_on(async move { client.server_info().await }))
            .map(PyServerInfo::from)
            .map_err(net_err_to_py)
    }

    /// Asynchronously returns server product, version, and negotiated wire protocol metadata.
    fn server_info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            client
                .server_info()
                .await
                .map(PyServerInfo::from)
                .map_err(net_err_to_py)
        })
    }

    /// Synchronously ensures a PostgreSQL server supports SQL/PGQ (cached per physical connection).
    fn ensure_pgq_support_sync(&self, py: Python<'_>) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        py.detach(|| get_tokio_runtime().block_on(async move { client.ensure_pgq_support().await }))
            .map_err(net_err_to_py)
    }

    /// Asynchronously ensures a PostgreSQL server supports SQL/PGQ (cached per physical connection).
    fn ensure_pgq_support<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            client.ensure_pgq_support().await.map_err(net_err_to_py)
        })
    }

    /// Synchronously executes a query releasing the Python GIL during network I/O.
    ///
    /// Returns a row-backed result: decoded [`voyager_drivers::ResultValue`] rows
    /// without building an Apache Arrow `RecordBatch`.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute_sync<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<PyNativeQueryResult> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let params_map = py_dict_to_params(params)?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        let query_result = py
            .detach(|| {
                get_tokio_runtime().block_on(async move {
                    client
                        .execute_rows_with_options(&query, &params_map, &exec_opts)
                        .await
                })
            })
            .map_err(net_err_to_py)?;

        emit_driver_warnings(py, &query_result.warnings)?;
        query_result_to_py(query_result)
    }

    /// Synchronously executes a query returning canonical Arrow only.
    ///
    /// Retains no `result_rows`/`bolt_rows`; used by `execute_to_arrow()` and
    /// `execute_to_polars()`.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute_arrow_sync<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<PyNativeQueryResult> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let params_map = py_dict_to_params(params)?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        let query_result = py
            .detach(|| {
                get_tokio_runtime().block_on(async move {
                    client
                        .execute_arrow_with_options(&query, &params_map, &exec_opts)
                        .await
                })
            })
            .map_err(net_err_to_py)?;

        emit_driver_warnings(py, &query_result.warnings)?;
        query_result_to_py_arrow(query_result)
    }

    /// Asynchronously executes a query returning a Python asyncio Future.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let params_map = py_dict_to_params(params)?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            let query_result = client
                .execute_rows_with_options(&query, &params_map, &exec_opts)
                .await
                .map_err(net_err_to_py)?;
            if !query_result.warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &query_result.warnings))?;
            }
            query_result_to_py(query_result)
        })
    }

    /// Asynchronously executes a query returning canonical Arrow only.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute_arrow<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let params_map = py_dict_to_params(params)?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            let query_result = client
                .execute_arrow_with_options(&query, &params_map, &exec_opts)
                .await
                .map_err(net_err_to_py)?;
            if !query_result.warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &query_result.warnings))?;
            }
            query_result_to_py_arrow(query_result)
        })
    }

    /// Synchronously opens a pull-based result stream over a pooled connection.
    #[pyo3(signature = (query, params=None, fetch_size=4_000, **options))]
    fn stream_sync<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        fetch_size: usize,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<PyNativeResultStream> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        if fetch_size == 0 {
            return Err(PyValueError::new_err("fetch_size must be at least 1"));
        }
        let params_map = py_dict_to_params(params)?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        let options = voyager_drivers::StreamOptions::new(fetch_size);
        let mut stream = py
            .detach(|| {
                get_tokio_runtime().block_on(async move {
                    client
                        .stream_with_options(&query, &params_map, options, &exec_opts)
                        .await
                })
            })
            .map_err(net_err_to_py)?;
        let warnings = stream.take_warnings();
        emit_driver_warnings(py, &warnings)?;
        Ok(PyNativeResultStream::from_standalone(stream))
    }

    /// Asynchronously opens a pull-based result stream over a pooled connection.
    #[pyo3(signature = (query, params=None, fetch_size=4_000, **options))]
    fn stream<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        fetch_size: usize,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        if fetch_size == 0 {
            return Err(PyValueError::new_err("fetch_size must be at least 1"));
        }
        let params_map = py_dict_to_params(params)?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        let options = voyager_drivers::StreamOptions::new(fetch_size);
        tokio_future_into_py(py, async move {
            let mut stream = client
                .stream_with_options(&query, &params_map, options, &exec_opts)
                .await
                .map_err(net_err_to_py)?;
            let warnings = stream.take_warnings();
            if !warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &warnings))?;
            }
            Ok(PyNativeResultStream::from_standalone(stream))
        })
    }

    /// Diagnostic pool telemetry snapshot for tests and connection-lease assertions.
    fn _pool_metrics<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let pool = self.client.pool();
        let snap = pool.metrics();
        let dict = PyDict::new(py);
        dict.set_item("active_count", pool.active_count())?;
        dict.set_item("idle_count", pool.idle_count())?;
        dict.set_item("total_count", pool.total_count())?;
        dict.set_item("max_size", pool.max_size())?;
        dict.set_item("acquire_count", snap.acquire_count)?;
        dict.set_item("acquire_timeout_count", snap.acquire_timeout_count)?;
        dict.set_item("connections_created", snap.connections_created)?;
        dict.set_item("connections_evicted", snap.connections_evicted)?;
        dict.set_item(
            "connections_failed_health_check",
            snap.connections_failed_health_check,
        )?;
        Ok(dict)
    }

    /// Synchronously checks database connectivity.
    fn ping_sync(&self, py: Python<'_>) -> PyResult<bool> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        py.detach(|| get_tokio_runtime().block_on(async move { client.ping().await }))
            .map(|_| true)
            .map_err(net_err_to_py)
    }

    /// Asynchronously checks database connectivity.
    fn ping<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            client.ping().await.map(|_| true).map_err(net_err_to_py)
        })
    }

    /// Synchronously leases one pooled connection and begins a native transaction.
    ///
    /// A `read_only=True` option on a writable client applies the client-side
    /// mutation check to statements in this transaction on products that do not
    /// positively enforce Bolt read mode; recognised Neo4j and Memgraph
    /// transactions opened in read mode rely on server enforcement.
    #[pyo3(signature = (**options))]
    fn begin_transaction_sync<'py>(
        &self,
        py: Python<'py>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<PyNativeTransaction> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        let server_info = py.detach(|| {
            get_tokio_runtime().block_on(async {
                let info_client = client.clone();
                info_client.server_info().await.unwrap_or_default()
            })
        });
        let mut tx = py
            .detach(|| {
                get_tokio_runtime().block_on(async move {
                    client.begin_transaction_with_options(&exec_opts).await
                })
            })
            .map_err(net_err_to_py)?;
        let warnings = tx.take_warnings();
        emit_driver_warnings(py, &warnings)?;
        Ok(PyNativeTransaction::from_handle(tx, server_info))
    }

    /// Asynchronously leases one pooled connection and begins a native transaction.
    ///
    /// A `read_only=True` option on a writable client applies the client-side
    /// mutation check to statements in this transaction on products that do not
    /// positively enforce Bolt read mode; recognised Neo4j and Memgraph
    /// transactions opened in read mode rely on server enforcement.
    #[pyo3(signature = (**options))]
    fn begin_transaction<'py>(
        &self,
        py: Python<'py>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeClient")?;
        let exec_opts = execute_options_from_kwargs(options)?;
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            let server_info = client.server_info().await.unwrap_or_default();
            let mut tx = client
                .begin_transaction_with_options(&exec_opts)
                .await
                .map_err(net_err_to_py)?;
            let warnings = tx.take_warnings();
            if !warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &warnings))?;
            }
            Ok(PyNativeTransaction::from_handle(tx, server_info))
        })
    }

    /// Closes the connection pool synchronously.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        if self.creator_pid != std::process::id() {
            // Never await parent pool shutdown or send wire close frames from a forked child.
            return Ok(());
        }
        let client = self.client.clone();
        py.detach(|| get_tokio_runtime().block_on(async move { client.close().await }));
        Ok(())
    }

    /// Asynchronously closes the connection pool without blocking the event loop.
    fn close_async<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.creator_pid != std::process::id() {
            return tokio_future_into_py(py, async move { Ok(()) });
        }
        let client = self.client.clone();
        tokio_future_into_py(py, async move {
            client.close().await;
            Ok(())
        })
    }
}

type NativeTransactionHandle =
    voyager_drivers::NativeTransaction<Box<dyn voyager_drivers::AsyncConnection>>;

const TX_STATE_ACTIVE: u8 = 1;
const TX_STATE_COMMITTED: u8 = 2;
const TX_STATE_ROLLED_BACK: u8 = 3;
const TX_STATE_FAILED: u8 = 4;

/// Marks a PyO3 transaction failed if its future is cancelled mid-await.
///
/// The taken [`NativeTransaction`] is dropped on cancellation, which marks its
/// pooled connection broken (never RESET/reused with in-flight frames). The
/// guard additionally records the FAILED lifecycle state so Python sees an
/// aborted transaction instead of a stale ACTIVE handle with no connection.
struct TxFutureGuard {
    inner: Arc<parking_lot::Mutex<Option<NativeTransactionHandle>>>,
    state: Arc<AtomicU8>,
    armed: bool,
}

impl TxFutureGuard {
    fn new(
        inner: Arc<parking_lot::Mutex<Option<NativeTransactionHandle>>>,
        state: Arc<AtomicU8>,
    ) -> Self {
        Self {
            inner,
            state,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TxFutureGuard {
    fn drop(&mut self) {
        if self.armed {
            self.state.store(TX_STATE_FAILED, Ordering::Release);
            self.inner.lock().take();
        }
    }
}

fn native_transaction_state_code(state: voyager_drivers::NativeTransactionState) -> u8 {
    match state {
        voyager_drivers::NativeTransactionState::Active => TX_STATE_ACTIVE,
        voyager_drivers::NativeTransactionState::Failed => TX_STATE_FAILED,
        voyager_drivers::NativeTransactionState::Committed => TX_STATE_COMMITTED,
        voyager_drivers::NativeTransactionState::RolledBack => TX_STATE_ROLLED_BACK,
        _ => TX_STATE_FAILED,
    }
}

/// Native explicit database transaction holding one pooled connection.
#[pyclass(name = "NativeTransaction")]
pub struct PyNativeTransaction {
    inner: Arc<parking_lot::Mutex<Option<NativeTransactionHandle>>>,
    state: Arc<AtomicU8>,
    supports_savepoints: bool,
    last_bookmark: Arc<parking_lot::Mutex<Option<String>>>,
    active_cancel: Arc<parking_lot::Mutex<Option<voyager_drivers::CancelHandle>>>,
    creator_pid: u32,
    server_info: voyager_drivers::ServerInfo,
}

impl PyNativeTransaction {
    fn from_handle(tx: NativeTransactionHandle, server_info: voyager_drivers::ServerInfo) -> Self {
        let supports_savepoints = tx.supports_savepoints();
        let last_bookmark = tx.last_bookmark().map(str::to_string);
        Self {
            inner: Arc::new(parking_lot::Mutex::new(Some(tx))),
            state: Arc::new(AtomicU8::new(TX_STATE_ACTIVE)),
            supports_savepoints,
            last_bookmark: Arc::new(parking_lot::Mutex::new(last_bookmark)),
            active_cancel: Arc::new(parking_lot::Mutex::new(None)),
            creator_pid: std::process::id(),
            server_info,
        }
    }

    fn ensure_active(&self) -> PyResult<()> {
        match self.state.load(Ordering::Acquire) {
            TX_STATE_ACTIVE => Ok(()),
            TX_STATE_FAILED => Err(make_native_transaction_err(
                "transaction is aborted; roll back before executing or committing more statements",
            )),
            _ => Err(make_native_transaction_err(
                "Transaction is not active; it was already committed or rolled back",
            )),
        }
    }

    fn ensure_rollback_allowed(&self) -> PyResult<()> {
        match self.state.load(Ordering::Acquire) {
            TX_STATE_ACTIVE | TX_STATE_FAILED => Ok(()),
            _ => Err(make_native_transaction_err(
                "Transaction is not active; it was already committed or rolled back",
            )),
        }
    }

    fn sync_state_from_handle(&self, tx: &NativeTransactionHandle) {
        self.state
            .store(native_transaction_state_code(tx.state()), Ordering::Release);
    }

    fn take(&self) -> PyResult<NativeTransactionHandle> {
        self.inner.lock().take().ok_or_else(|| {
            make_native_transaction_err("Transaction is not active; no pooled connection is leased")
        })
    }

    fn put(&self, tx: NativeTransactionHandle) {
        *self.inner.lock() = Some(tx);
    }

    fn ensure_savepoints(&self) -> PyResult<()> {
        if self.supports_savepoints {
            Ok(())
        } else {
            Err(make_native_transaction_err(
                "Savepoints are not supported by this backend (Bolt/Neo4j/Memgraph has no savepoints)",
            ))
        }
    }
}

#[pymethods]
impl PyNativeTransaction {
    /// Returns the lifecycle state ('ACTIVE', 'COMMITTED', or 'ROLLED_BACK').
    #[getter]
    fn state(&self) -> &'static str {
        match self.state.load(Ordering::Acquire) {
            TX_STATE_COMMITTED => "COMMITTED",
            TX_STATE_ROLLED_BACK => "ROLLED_BACK",
            TX_STATE_FAILED => "FAILED",
            _ => "ACTIVE",
        }
    }

    /// Returns `true` while the transaction accepts statements.
    #[getter]
    fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == TX_STATE_ACTIVE
    }

    /// Returns `true` when this transaction supports real savepoints.
    #[getter]
    fn supports_savepoints(&self) -> bool {
        self.supports_savepoints
    }

    /// Returns `true` while a streaming cursor is active on this transaction.
    #[getter]
    fn has_open_stream(&self) -> bool {
        self.inner
            .lock()
            .as_ref()
            .is_some_and(|tx| tx.has_open_stream())
    }

    /// Server metadata from the connection leased by this transaction, when available.
    #[getter]
    fn server_info(&self) -> PyServerInfo {
        PyServerInfo::from(self.server_info.clone())
    }

    /// Most recent causal consistency bookmark observed on this transaction, if any.
    #[getter]
    fn last_bookmark(&self) -> Option<String> {
        self.last_bookmark.lock().clone()
    }

    /// Cancels any currently running statement or stream on this transaction.
    fn cancel(&self) -> bool {
        if let Some(ref handle) = *self.active_cancel.lock() {
            handle.cancel()
        } else {
            false
        }
    }

    /// Synchronously ensures a PostgreSQL transaction supports SQL/PGQ (cached per physical connection).
    fn ensure_pgq_support_sync(&self, py: Python<'_>) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let mut tx = self.take()?;
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async { tx.ensure_pgq_support().await });
            (tx, result)
        });
        self.sync_state_from_handle(&tx);
        self.put(tx);
        result.map_err(net_err_to_py)
    }

    /// Asynchronously ensures a PostgreSQL transaction supports SQL/PGQ (cached per physical connection).
    fn ensure_pgq_support<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let mut tx = self.take()?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        tokio_future_into_py(py, async move {
            let result = tx.ensure_pgq_support().await;
            state.store(native_transaction_state_code(tx.state()), Ordering::Release);
            *inner.lock() = Some(tx);
            result.map_err(net_err_to_py)
        })
    }

    /// Synchronously executes a statement inside the transaction.
    ///
    /// Returns a row-backed result without building an untransported Arrow batch.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute_sync(
        &self,
        py: Python<'_>,
        query: String,
        params: Option<Bound<'_, PyDict>>,
        options: Option<Bound<'_, PyDict>>,
    ) -> PyResult<PyNativeQueryResult> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let params_map = py_dict_to_params(params)?;
        let mut exec_opts = execute_options_from_kwargs(options)?;
        let op_cancel = exec_opts
            .cancel
            .clone()
            .unwrap_or_else(voyager_drivers::CancelHandle::new);
        exec_opts.cancel = Some(op_cancel.clone());
        *self.active_cancel.lock() = Some(op_cancel);
        let mut tx = match self.take() {
            Ok(tx) => tx,
            Err(e) => {
                *self.active_cancel.lock() = None;
                return Err(e);
            }
        };
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async {
                tx.execute_rows_with_options(&query, &params_map, &exec_opts)
                    .await
            });
            (tx, result)
        });
        *self.active_cancel.lock() = None;
        if let Some(bm) = tx.last_bookmark() {
            *self.last_bookmark.lock() = Some(bm.to_string());
        }
        self.sync_state_from_handle(&tx);
        self.put(tx);
        let query_result = result.map_err(net_err_to_py)?;
        emit_driver_warnings(py, &query_result.warnings)?;
        query_result_to_py(query_result)
    }

    /// Synchronously executes a statement inside the transaction returning Arrow only.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute_arrow_sync(
        &self,
        py: Python<'_>,
        query: String,
        params: Option<Bound<'_, PyDict>>,
        options: Option<Bound<'_, PyDict>>,
    ) -> PyResult<PyNativeQueryResult> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let params_map = py_dict_to_params(params)?;
        let mut exec_opts = execute_options_from_kwargs(options)?;
        let op_cancel = exec_opts
            .cancel
            .clone()
            .unwrap_or_else(voyager_drivers::CancelHandle::new);
        exec_opts.cancel = Some(op_cancel.clone());
        *self.active_cancel.lock() = Some(op_cancel);
        let mut tx = match self.take() {
            Ok(tx) => tx,
            Err(e) => {
                *self.active_cancel.lock() = None;
                return Err(e);
            }
        };
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async {
                tx.execute_arrow_with_options(&query, &params_map, &exec_opts)
                    .await
            });
            (tx, result)
        });
        *self.active_cancel.lock() = None;
        if let Some(bm) = tx.last_bookmark() {
            *self.last_bookmark.lock() = Some(bm.to_string());
        }
        self.sync_state_from_handle(&tx);
        self.put(tx);
        let query_result = result.map_err(net_err_to_py)?;
        emit_driver_warnings(py, &query_result.warnings)?;
        query_result_to_py_arrow(query_result)
    }

    /// Asynchronously executes a statement inside the transaction.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let params_map = py_dict_to_params(params)?;
        let mut exec_opts = execute_options_from_kwargs(options)?;
        let op_cancel = exec_opts
            .cancel
            .clone()
            .unwrap_or_else(voyager_drivers::CancelHandle::new);
        exec_opts.cancel = Some(op_cancel.clone());
        *self.active_cancel.lock() = Some(op_cancel);
        let inner = self.inner.clone();
        let state = self.state.clone();
        let last_bookmark = self.last_bookmark.clone();
        let active_cancel = self.active_cancel.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    *active_cancel.lock() = None;
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let result = tx
                .execute_rows_with_options(&query, &params_map, &exec_opts)
                .await;
            *active_cancel.lock() = None;
            if let Some(bm) = tx.last_bookmark() {
                *last_bookmark.lock() = Some(bm.to_string());
            }
            let tx_state = tx.state();
            *inner.lock() = Some(tx);
            state.store(native_transaction_state_code(tx_state), Ordering::Release);
            guard.disarm();
            let query_result = result.map_err(net_err_to_py)?;
            if !query_result.warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &query_result.warnings))?;
            }
            query_result_to_py(query_result)
        })
    }

    /// Asynchronously executes a statement inside the transaction returning Arrow only.
    #[pyo3(signature = (query, params=None, **options))]
    fn execute_arrow<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let params_map = py_dict_to_params(params)?;
        let mut exec_opts = execute_options_from_kwargs(options)?;
        let op_cancel = exec_opts
            .cancel
            .clone()
            .unwrap_or_else(voyager_drivers::CancelHandle::new);
        exec_opts.cancel = Some(op_cancel.clone());
        *self.active_cancel.lock() = Some(op_cancel);
        let inner = self.inner.clone();
        let state = self.state.clone();
        let last_bookmark = self.last_bookmark.clone();
        let active_cancel = self.active_cancel.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    *active_cancel.lock() = None;
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let result = tx
                .execute_arrow_with_options(&query, &params_map, &exec_opts)
                .await;
            *active_cancel.lock() = None;
            if let Some(bm) = tx.last_bookmark() {
                *last_bookmark.lock() = Some(bm.to_string());
            }
            let tx_state = tx.state();
            *inner.lock() = Some(tx);
            state.store(native_transaction_state_code(tx_state), Ordering::Release);
            guard.disarm();
            let query_result = result.map_err(net_err_to_py)?;
            if !query_result.warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &query_result.warnings))?;
            }
            query_result_to_py_arrow(query_result)
        })
    }

    /// Synchronously opens a pull-based result stream inside this transaction.
    #[pyo3(signature = (query, params=None, fetch_size=4_000, **options))]
    fn stream_sync(
        &self,
        py: Python<'_>,
        query: String,
        params: Option<Bound<'_, PyDict>>,
        fetch_size: usize,
        options: Option<Bound<'_, PyDict>>,
    ) -> PyResult<PyNativeResultStream> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        if fetch_size == 0 {
            return Err(PyValueError::new_err("fetch_size must be at least 1"));
        }
        self.ensure_active()?;
        let params_map = py_dict_to_params(params)?;
        let mut exec_opts = execute_options_from_kwargs(options)?;
        let stream_cancel = exec_opts
            .cancel
            .clone()
            .unwrap_or_else(voyager_drivers::CancelHandle::new);
        exec_opts.cancel = Some(stream_cancel.clone());
        *self.active_cancel.lock() = Some(stream_cancel.clone());
        let options = voyager_drivers::StreamOptions::new(fetch_size);
        let mut tx = match self.take() {
            Ok(tx) => tx,
            Err(e) => {
                *self.active_cancel.lock() = None;
                return Err(e);
            }
        };
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async {
                tx.open_stream_cursor_with_options(&query, &params_map, &options, &exec_opts)
                    .await
            });
            (tx, result)
        });
        self.sync_state_from_handle(&tx);
        self.put(tx);
        let (cursor, warnings) = match result {
            Ok(pair) => pair,
            Err(e) => {
                *self.active_cancel.lock() = None;
                return Err(net_err_to_py(e));
            }
        };
        emit_driver_warnings(py, &warnings)?;
        Ok(PyNativeResultStream::from_transaction(
            self.inner.clone(),
            self.state.clone(),
            cursor,
            stream_cancel,
            Some(self.active_cancel.clone()),
        ))
    }

    /// Asynchronously opens a pull-based result stream inside this transaction.
    #[pyo3(signature = (query, params=None, fetch_size=4_000, **options))]
    fn stream<'py>(
        &self,
        py: Python<'py>,
        query: String,
        params: Option<Bound<'py, PyDict>>,
        fetch_size: usize,
        options: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        if fetch_size == 0 {
            return Err(PyValueError::new_err("fetch_size must be at least 1"));
        }
        self.ensure_active()?;
        let params_map = py_dict_to_params(params)?;
        let mut exec_opts = execute_options_from_kwargs(options)?;
        let stream_cancel = exec_opts
            .cancel
            .clone()
            .unwrap_or_else(voyager_drivers::CancelHandle::new);
        exec_opts.cancel = Some(stream_cancel.clone());
        *self.active_cancel.lock() = Some(stream_cancel.clone());
        let options = voyager_drivers::StreamOptions::new(fetch_size);
        let inner = self.inner.clone();
        let state = self.state.clone();
        let active_cancel = self.active_cancel.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    *active_cancel.lock() = None;
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let result = tx
                .open_stream_cursor_with_options(&query, &params_map, &options, &exec_opts)
                .await;
            let tx_state = tx.state();
            *inner.lock() = Some(tx);
            state.store(native_transaction_state_code(tx_state), Ordering::Release);
            guard.disarm();
            let (cursor, warnings) = match result {
                Ok(pair) => pair,
                Err(e) => {
                    *active_cancel.lock() = None;
                    return Err(net_err_to_py(e));
                }
            };
            if !warnings.is_empty() {
                Python::attach(|py| emit_driver_warnings(py, &warnings))?;
            }
            Ok(PyNativeResultStream::from_transaction(
                inner,
                state,
                cursor,
                stream_cancel,
                Some(active_cancel),
            ))
        })
    }

    /// Synchronously commits the transaction.
    fn commit_sync(&self, py: Python<'_>) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let mut tx = self.take()?;
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async { tx.commit().await });
            (tx, result)
        });
        if let Some(bm) = tx.last_bookmark() {
            *self.last_bookmark.lock() = Some(bm.to_string());
        }
        match result {
            Ok(_) => {
                self.state.store(TX_STATE_COMMITTED, Ordering::Release);
                Ok(())
            }
            Err(err) => {
                self.sync_state_from_handle(&tx);
                self.put(tx);
                Err(net_err_to_py(err))
            }
        }
    }

    /// Asynchronously commits the transaction.
    fn commit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        let last_bookmark = self.last_bookmark.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let commit_res = tx.commit().await;
            if let Some(bm) = tx.last_bookmark() {
                *last_bookmark.lock() = Some(bm.to_string());
            }
            match commit_res {
                Ok(_) => {
                    state.store(TX_STATE_COMMITTED, Ordering::Release);
                    guard.disarm();
                    Ok(())
                }
                Err(err) => {
                    let tx_state = tx.state();
                    *inner.lock() = Some(tx);
                    state.store(native_transaction_state_code(tx_state), Ordering::Release);
                    guard.disarm();
                    Err(net_err_to_py(err))
                }
            }
        })
    }

    /// Synchronously rolls the transaction back.
    fn rollback_sync(&self, py: Python<'_>) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_rollback_allowed()?;
        let mut tx = self.take()?;
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async { tx.rollback().await });
            (tx, result)
        });
        match result {
            Ok(()) => {
                self.state.store(TX_STATE_ROLLED_BACK, Ordering::Release);
                Ok(())
            }
            Err(err) => {
                self.sync_state_from_handle(&tx);
                self.put(tx);
                Err(net_err_to_py(err))
            }
        }
    }

    /// Asynchronously rolls the transaction back.
    fn rollback<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_rollback_allowed()?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            match tx.rollback().await {
                Ok(()) => {
                    state.store(TX_STATE_ROLLED_BACK, Ordering::Release);
                    guard.disarm();
                    Ok(())
                }
                Err(err) => {
                    let tx_state = tx.state();
                    *inner.lock() = Some(tx);
                    state.store(native_transaction_state_code(tx_state), Ordering::Release);
                    guard.disarm();
                    Err(net_err_to_py(err))
                }
            }
        })
    }

    /// Synchronously creates a real database savepoint.
    fn savepoint_sync(&self, py: Python<'_>, name: String) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        self.ensure_savepoints()?;
        let mut tx = self.take()?;
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async { tx.savepoint(&name).await });
            (tx, result)
        });
        self.sync_state_from_handle(&tx);
        self.put(tx);
        result.map_err(net_err_to_py)
    }

    /// Asynchronously creates a real database savepoint.
    fn savepoint<'py>(&self, py: Python<'py>, name: String) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        self.ensure_savepoints()?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let result = tx.savepoint(&name).await;
            let tx_state = tx.state();
            *inner.lock() = Some(tx);
            state.store(native_transaction_state_code(tx_state), Ordering::Release);
            guard.disarm();
            result.map_err(net_err_to_py)
        })
    }

    /// Synchronously rolls the transaction back to a savepoint.
    fn rollback_to_savepoint_sync(&self, py: Python<'_>, name: String) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_rollback_allowed()?;
        self.ensure_savepoints()?;
        let mut tx = self.take()?;
        let (tx, result) = py.detach(|| {
            let result =
                get_tokio_runtime().block_on(async { tx.rollback_to_savepoint(&name).await });
            (tx, result)
        });
        self.sync_state_from_handle(&tx);
        self.put(tx);
        result.map_err(net_err_to_py)
    }

    /// Asynchronously rolls the transaction back to a savepoint.
    fn rollback_to_savepoint<'py>(
        &self,
        py: Python<'py>,
        name: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_rollback_allowed()?;
        self.ensure_savepoints()?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let result = tx.rollback_to_savepoint(&name).await;
            let tx_state = tx.state();
            *inner.lock() = Some(tx);
            state.store(native_transaction_state_code(tx_state), Ordering::Release);
            guard.disarm();
            result.map_err(net_err_to_py)
        })
    }

    /// Synchronously releases a database savepoint.
    fn release_savepoint_sync(&self, py: Python<'_>, name: String) -> PyResult<()> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        self.ensure_savepoints()?;
        let mut tx = self.take()?;
        let (tx, result) = py.detach(|| {
            let result = get_tokio_runtime().block_on(async { tx.release_savepoint(&name).await });
            (tx, result)
        });
        self.sync_state_from_handle(&tx);
        self.put(tx);
        result.map_err(net_err_to_py)
    }

    /// Asynchronously releases a database savepoint.
    fn release_savepoint<'py>(&self, py: Python<'py>, name: String) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeTransaction")?;
        self.ensure_active()?;
        self.ensure_savepoints()?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        tokio_future_into_py(py, async move {
            let mut guard = TxFutureGuard::new(inner.clone(), state.clone());
            let mut tx = match inner.lock().take() {
                Some(tx) => tx,
                None => {
                    guard.disarm();
                    return Err(make_native_transaction_err("Transaction is not active"));
                }
            };
            let result = tx.release_savepoint(&name).await;
            let tx_state = tx.state();
            *inner.lock() = Some(tx);
            state.store(native_transaction_state_code(tx_state), Ordering::Release);
            guard.disarm();
            result.map_err(net_err_to_py)
        })
    }
}

const STREAM_STATE_ACTIVE: u8 = 1;
const STREAM_STATE_EXHAUSTED: u8 = 2;
const STREAM_STATE_CLOSED: u8 = 3;
const STREAM_STATE_FAILED: u8 = 4;

enum NativeStreamOwner {
    Standalone(voyager_drivers::ResultStream<Box<dyn voyager_drivers::AsyncConnection>>),
    Transaction {
        tx_inner: Arc<parking_lot::Mutex<Option<NativeTransactionHandle>>>,
        tx_state: Arc<AtomicU8>,
        cursor: voyager_drivers::StreamCursor,
        cancel_handle: voyager_drivers::CancelHandle,
        tx_active_cancel: Option<Arc<parking_lot::Mutex<Option<voyager_drivers::CancelHandle>>>>,
    },
}

impl NativeStreamOwner {
    fn summary(&self) -> &voyager_drivers::QuerySummary {
        match self {
            Self::Standalone(stream) => stream.summary(),
            Self::Transaction { cursor, .. } => cursor.summary(),
        }
    }

    fn is_wire_clean(&self) -> bool {
        match self {
            Self::Standalone(stream) => stream.is_wire_clean(),
            Self::Transaction { cursor, .. } => cursor.is_wire_clean(),
        }
    }

    fn clear_tx_active_cancel(&self) {
        if let Self::Transaction {
            tx_active_cancel: Some(slot),
            ..
        } = self
        {
            *slot.lock() = None;
        }
    }
}

impl Drop for NativeStreamOwner {
    fn drop(&mut self) {
        self.clear_tx_active_cancel();
        if let Self::Transaction {
            tx_inner,
            tx_state,
            cursor,
            cancel_handle,
            ..
        } = self
        {
            cancel_handle.cancel();
            if let Some(tx) = tx_inner.lock().as_mut()
                && tx.has_open_stream()
            {
                if !cursor.is_wire_clean() {
                    tx.abort_stream_on_drop();
                } else {
                    tx.clear_clean_stream(cursor);
                }
                tx_state.store(native_transaction_state_code(tx.state()), Ordering::Release);
            }
        }
    }
}

/// Marks a PyO3 result stream closed and drops any checked-out owner if its
/// asyncio future is cancelled mid-await.
struct StreamFutureGuard {
    inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: Arc<AtomicU8>,
    armed: bool,
}

impl StreamFutureGuard {
    fn new(
        inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
        state: Arc<AtomicU8>,
    ) -> Self {
        Self {
            inner,
            state,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StreamFutureGuard {
    fn drop(&mut self) {
        if self.armed {
            self.state.store(STREAM_STATE_CLOSED, Ordering::Release);
            self.inner.lock().take();
        }
    }
}

#[derive(Debug)]
enum StreamOpError {
    Net(voyager_drivers::NetError),
    Transaction(String),
    Runtime(String),
}

impl StreamOpError {
    fn into_py_err(self) -> PyErr {
        match self {
            Self::Net(err) => net_err_to_py(err),
            Self::Transaction(msg) => make_native_transaction_err(msg),
            Self::Runtime(msg) => PyRuntimeError::new_err(msg),
        }
    }
}

impl std::fmt::Display for StreamOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Net(err) => write!(f, "{err}"),
            Self::Transaction(msg) | Self::Runtime(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for StreamOpError {}

async fn pull_next_chunk_async(
    inner: &Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: &Arc<AtomicU8>,
    summary: &Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
) -> Result<Option<voyager_drivers::ResultChunk>, StreamOpError> {
    if state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
        return Ok(None);
    }
    let mut owner = match inner.lock().take() {
        Some(owner) => owner,
        None => {
            if state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
                return Ok(None);
            }
            return Err(StreamOpError::Runtime(
                "NativeResultStream operation is already in progress".to_string(),
            ));
        }
    };

    let mut keep_owner_on_busy = false;
    let result = match &mut owner {
        NativeStreamOwner::Standalone(stream) => {
            stream.next_chunk().await.map_err(StreamOpError::Net)
        }
        NativeStreamOwner::Transaction {
            tx_inner,
            tx_state,
            cursor,
            cancel_handle,
            ..
        } => {
            let taken_tx = tx_inner.lock().take();
            match taken_tx {
                Some(mut tx) => {
                    let mut tx_guard = TxFutureGuard::new(tx_inner.clone(), tx_state.clone());
                    let res = tx
                        .next_stream_chunk_with_cancel(cursor, Some(cancel_handle))
                        .await;
                    let new_tx_state = tx.state();
                    *tx_inner.lock() = Some(tx);
                    tx_state.store(
                        native_transaction_state_code(new_tx_state),
                        Ordering::Release,
                    );
                    tx_guard.disarm();
                    res.map_err(StreamOpError::Net)
                }
                None => {
                    if tx_state.load(Ordering::Acquire) != TX_STATE_ACTIVE {
                        state.store(STREAM_STATE_CLOSED, Ordering::Release);
                        Err(StreamOpError::Transaction(
                            "Transaction is not active; stream cannot continue".to_string(),
                        ))
                    } else {
                        keep_owner_on_busy = true;
                        Err(StreamOpError::Runtime(
                            "Transaction operation is already in progress".to_string(),
                        ))
                    }
                }
            }
        }
    };

    *summary.lock() = owner.summary().clone();

    match result {
        Ok(Some(chunk)) => {
            *inner.lock() = Some(owner);
            Ok(Some(chunk))
        }
        Ok(None) => {
            owner.clear_tx_active_cancel();
            state.store(STREAM_STATE_EXHAUSTED, Ordering::Release);
            drop(owner);
            Ok(None)
        }
        Err(err) => {
            if keep_owner_on_busy {
                *inner.lock() = Some(owner);
            } else if state.load(Ordering::Acquire) == STREAM_STATE_ACTIVE {
                owner.clear_tx_active_cancel();
                state.store(STREAM_STATE_FAILED, Ordering::Release);
                drop(owner);
            } else {
                owner.clear_tx_active_cancel();
                drop(owner);
            }
            Err(err)
        }
    }
}

async fn close_stream_async(
    inner: &Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: &Arc<AtomicU8>,
    summary: &Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
    target_state: u8,
) -> Result<(), StreamOpError> {
    if state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
        return Ok(());
    }
    let Some(mut owner) = inner.lock().take() else {
        state.store(target_state, Ordering::Release);
        return Ok(());
    };

    let result = match &mut owner {
        NativeStreamOwner::Standalone(stream) => stream.close().await,
        NativeStreamOwner::Transaction {
            tx_inner,
            tx_state,
            cursor,
            cancel_handle,
            ..
        } => {
            let taken_tx = tx_inner.lock().take();
            match taken_tx {
                Some(mut tx) => {
                    let mut tx_guard = TxFutureGuard::new(tx_inner.clone(), tx_state.clone());
                    let res = tx
                        .close_stream_cursor_with_cancel(cursor, Some(cancel_handle))
                        .await;
                    let new_tx_state = tx.state();
                    *tx_inner.lock() = Some(tx);
                    tx_state.store(
                        native_transaction_state_code(new_tx_state),
                        Ordering::Release,
                    );
                    tx_guard.disarm();
                    res
                }
                None => Ok(()),
            }
        }
    };

    *summary.lock() = owner.summary().clone();
    state.store(target_state, Ordering::Release);
    drop(owner);
    result.map_err(StreamOpError::Net)
}

async fn pull_next_chunk_guarded(
    inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: Arc<AtomicU8>,
    summary: Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
) -> PyResult<Option<PyArrowStream>> {
    let mut guard = StreamFutureGuard::new(inner.clone(), state.clone());
    let result = pull_next_chunk_async(&inner, &state, &summary).await;
    guard.disarm();
    match result {
        Ok(Some(chunk)) => Ok(Some(PyArrowStream::from_result_chunk(chunk))),
        Ok(None) => Ok(None),
        Err(err) => Err(err.into_py_err()),
    }
}

async fn pull_next_dicts_guarded(
    inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: Arc<AtomicU8>,
    summary: Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
) -> PyResult<Option<Py<PyList>>> {
    let mut guard = StreamFutureGuard::new(inner.clone(), state.clone());
    let result = pull_next_chunk_async(&inner, &state, &summary).await;
    guard.disarm();
    match result {
        Ok(Some(chunk)) => Python::attach(|py| {
            let list = values::result_rows_to_py_dicts(&chunk.columns, &chunk.rows, py)?;
            Ok(Some(list.unbind()))
        }),
        Ok(None) => Ok(None),
        Err(err) => Err(err.into_py_err()),
    }
}

struct NativeArrowStreamReader {
    locked_schema: Arc<arrow_schema::Schema>,
    pending_first: Option<arrow_array::RecordBatch>,
    inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: Arc<AtomicU8>,
    summary: Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
    creator_pid: u32,
}

impl NativeArrowStreamReader {
    fn empty(locked_schema: Arc<arrow_schema::Schema>) -> Self {
        Self {
            locked_schema,
            pending_first: None,
            inner: Arc::new(parking_lot::Mutex::new(None)),
            state: Arc::new(AtomicU8::new(STREAM_STATE_EXHAUSTED)),
            summary: Arc::new(parking_lot::Mutex::new(
                voyager_drivers::QuerySummary::empty(),
            )),
            creator_pid: std::process::id(),
        }
    }

    fn new(
        locked_schema: Arc<arrow_schema::Schema>,
        pending_first: Option<arrow_array::RecordBatch>,
        inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
        state: Arc<AtomicU8>,
        summary: Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
    ) -> Self {
        Self {
            locked_schema,
            pending_first,
            inner,
            state,
            summary,
            creator_pid: std::process::id(),
        }
    }
}

impl Iterator for NativeArrowStreamReader {
    type Item = Result<arrow_array::RecordBatch, arrow_schema::ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        let current_pid = std::process::id();
        if self.creator_pid != current_pid {
            return Some(Err(arrow_schema::ArrowError::ExternalError(Box::new(
                StreamOpError::Runtime(format!(
                    "NativeArrowStreamReader cannot be used in a forked child process (created in PID {}, used in PID {current_pid})",
                    self.creator_pid
                )),
            ))));
        }
        if let Some(first) = self.pending_first.take() {
            return Some(Ok(first));
        }
        if self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
            return None;
        }
        let next_chunk = Python::attach(|py| {
            py.detach(|| {
                get_tokio_runtime().block_on(pull_next_chunk_async(
                    &self.inner,
                    &self.state,
                    &self.summary,
                ))
            })
        });
        match next_chunk {
            Ok(Some(chunk)) => {
                let batch = match chunk.to_record_batch() {
                    Ok(batch) => batch,
                    Err(err) => {
                        Python::attach(|py| {
                            py.detach(|| {
                                let _ = get_tokio_runtime().block_on(close_stream_async(
                                    &self.inner,
                                    &self.state,
                                    &self.summary,
                                    STREAM_STATE_FAILED,
                                ));
                            })
                        });
                        return Some(Err(arrow_schema::ArrowError::ExternalError(Box::new(err))));
                    }
                };
                match stream_schema::reconcile_batch_to_schema(&batch, &self.locked_schema) {
                    Ok(reconciled) => Some(Ok(reconciled)),
                    Err(drift) => {
                        Python::attach(|py| {
                            py.detach(|| {
                                let _ = get_tokio_runtime().block_on(close_stream_async(
                                    &self.inner,
                                    &self.state,
                                    &self.summary,
                                    STREAM_STATE_FAILED,
                                ));
                            })
                        });
                        Some(Err(arrow_schema::ArrowError::InvalidArgumentError(
                            drift.to_string(),
                        )))
                    }
                }
            }
            Ok(None) => None,
            Err(err) => Some(Err(arrow_schema::ArrowError::ExternalError(Box::new(err)))),
        }
    }
}

impl arrow_array::RecordBatchReader for NativeArrowStreamReader {
    fn schema(&self) -> Arc<arrow_schema::Schema> {
        Arc::clone(&self.locked_schema)
    }
}

impl Drop for NativeArrowStreamReader {
    fn drop(&mut self) {
        if self.state.load(Ordering::Acquire) == STREAM_STATE_ACTIVE {
            self.state.store(STREAM_STATE_CLOSED, Ordering::Release);
            drop(self.inner.lock().take());
        }
    }
}

/// Pull-based native result stream yielding row-backed `ArrowStream` chunks on demand.
///
/// Always close server-side streams explicitly (`close_sync()`, `await close()`, or via
/// `with`/`async with`) so unread wire frames are discarded and the pooled connection is
/// reused. Dropping an unclosed server-streaming `NativeResultStream` emits a
/// `ResourceWarning` and synchronously marks the socket broken without blocking I/O so the
/// pool replaces it on the next acquire.
#[pyclass(name = "NativeResultStream")]
pub struct PyNativeResultStream {
    inner: Arc<parking_lot::Mutex<Option<NativeStreamOwner>>>,
    state: Arc<AtomicU8>,
    columns: Arc<[String]>,
    column_hints: Arc<[voyager_drivers::value::arrow::ColumnHint]>,
    is_server_streaming: bool,
    summary: Arc<parking_lot::Mutex<voyager_drivers::QuerySummary>>,
    consumed: Arc<AtomicBool>,
    suppress_drop_warning: Arc<AtomicBool>,
    locked_arrow_schema: Arc<parking_lot::Mutex<Option<Arc<arrow_schema::Schema>>>>,
    cancel_handle: voyager_drivers::CancelHandle,
    creator_pid: u32,
    server_info: voyager_drivers::ServerInfo,
}

impl PyNativeResultStream {
    fn from_standalone(
        stream: voyager_drivers::ResultStream<Box<dyn voyager_drivers::AsyncConnection>>,
    ) -> Self {
        let columns: Arc<[String]> = Arc::from(stream.columns());
        let column_hints: Arc<[voyager_drivers::value::arrow::ColumnHint]> =
            Arc::from(stream.column_hints());
        let is_server_streaming = stream.is_server_streaming();
        let summary = stream.summary().clone();
        let cancel_handle = stream.cancel_handle();
        let server_info = stream.server_info();
        Self {
            inner: Arc::new(parking_lot::Mutex::new(Some(
                NativeStreamOwner::Standalone(stream),
            ))),
            state: Arc::new(AtomicU8::new(STREAM_STATE_ACTIVE)),
            columns,
            column_hints,
            is_server_streaming,
            summary: Arc::new(parking_lot::Mutex::new(summary)),
            consumed: Arc::new(AtomicBool::new(false)),
            suppress_drop_warning: Arc::new(AtomicBool::new(false)),
            locked_arrow_schema: Arc::new(parking_lot::Mutex::new(None)),
            cancel_handle,
            creator_pid: std::process::id(),
            server_info,
        }
    }

    fn from_transaction(
        tx_inner: Arc<parking_lot::Mutex<Option<NativeTransactionHandle>>>,
        tx_state: Arc<AtomicU8>,
        cursor: voyager_drivers::StreamCursor,
        cancel_handle: voyager_drivers::CancelHandle,
        tx_active_cancel: Option<Arc<parking_lot::Mutex<Option<voyager_drivers::CancelHandle>>>>,
    ) -> Self {
        let columns = cursor.columns().clone();
        let column_hints = cursor.column_hints().clone();
        let is_server_streaming = cursor.is_server_streaming();
        let summary = cursor.summary().clone();
        Self {
            inner: Arc::new(parking_lot::Mutex::new(Some(
                NativeStreamOwner::Transaction {
                    tx_inner,
                    tx_state,
                    cursor,
                    cancel_handle: cancel_handle.clone(),
                    tx_active_cancel,
                },
            ))),
            state: Arc::new(AtomicU8::new(STREAM_STATE_ACTIVE)),
            columns,
            column_hints,
            is_server_streaming,
            summary: Arc::new(parking_lot::Mutex::new(summary)),
            consumed: Arc::new(AtomicBool::new(false)),
            suppress_drop_warning: Arc::new(AtomicBool::new(false)),
            locked_arrow_schema: Arc::new(parking_lot::Mutex::new(None)),
            cancel_handle,
            creator_pid: std::process::id(),
            server_info: voyager_drivers::ServerInfo::default(),
        }
    }

    fn empty_schema_for_stream(&self) -> PyResult<Arc<arrow_schema::Schema>> {
        let batch = voyager_drivers::value::arrow::values_to_record_batch_with_hints(
            &self.columns,
            &[],
            &self.column_hints,
        )
        .map_err(errors::net_err_to_py)?;
        let schema = batch.schema();
        *self.locked_arrow_schema.lock() = Some(Arc::clone(&schema));
        Ok(schema)
    }

    fn maybe_warn_unclosed(&self, py: Python<'_>) {
        if !self.is_server_streaming || self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
            return;
        }
        let wire_unclean = self
            .inner
            .lock()
            .as_ref()
            .is_some_and(|owner| !owner.is_wire_clean());
        if wire_unclean && !self.suppress_drop_warning.swap(true, Ordering::AcqRel) {
            let _ = PyErr::warn(
                py,
                &py.get_type::<pyo3::exceptions::PyResourceWarning>(),
                c"Unclosed server-side NativeResultStream; call close() or close_sync() (or use a with/async with block) to reuse its pooled connection",
                1,
            );
        }
    }
}

impl Drop for PyNativeResultStream {
    fn drop(&mut self) {
        if self.is_server_streaming && self.state.load(Ordering::Acquire) == STREAM_STATE_ACTIVE {
            Python::try_attach(|py| self.maybe_warn_unclosed(py));
        }
    }
}

#[pymethods]
impl PyNativeResultStream {
    /// Ordered list of projected return column names.
    #[getter]
    fn columns(&self) -> Vec<String> {
        self.columns.to_vec()
    }

    /// Returns `true` when rows are pulled incrementally from the server over the wire.
    #[getter]
    fn is_server_streaming(&self) -> bool {
        self.is_server_streaming
    }

    /// Returns `true` once the stream is exhausted, explicitly closed, or failed.
    #[getter]
    fn is_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE
    }

    /// Returns whether `__arrow_c_stream__` has already been called on this stream.
    #[getter]
    fn is_consumed(&self) -> bool {
        self.consumed.load(Ordering::SeqCst)
    }

    /// Server metadata from the connection that opened this stream, when available.
    #[getter]
    fn server_info(&self) -> PyServerInfo {
        PyServerInfo::from(self.server_info.clone())
    }

    /// Cooperative `CancelHandle` bound to this stream.
    #[getter]
    fn cancel_handle(&self) -> PyCancelHandle {
        PyCancelHandle {
            inner: self.cancel_handle.clone(),
        }
    }

    /// Signals cancellation for any active or pending pull on this stream.
    fn cancel(&self) -> bool {
        self.cancel_handle.cancel()
    }

    /// Returns `true` if cancellation has been triggered on this stream.
    #[getter]
    fn is_cancelled(&self) -> bool {
        self.cancel_handle.is_cancelled()
    }

    /// Number of graph nodes created by the query.
    #[getter]
    fn nodes_created(&self) -> u64 {
        self.summary.lock().nodes_created
    }

    /// Number of graph nodes deleted by the query.
    #[getter]
    fn nodes_deleted(&self) -> u64 {
        self.summary.lock().nodes_deleted
    }

    /// Number of graph relationships created by the query.
    #[getter]
    fn relationships_created(&self) -> u64 {
        self.summary.lock().relationships_created
    }

    /// Number of graph relationships deleted by the query.
    #[getter]
    fn relationships_deleted(&self) -> u64 {
        self.summary.lock().relationships_deleted
    }

    /// Number of properties set or updated on nodes/relationships.
    #[getter]
    fn properties_set(&self) -> u64 {
        self.summary.lock().properties_set
    }

    /// Total server-side execution duration in milliseconds.
    #[getter]
    fn execution_time_ms(&self) -> u64 {
        self.summary.lock().execution_time_ms
    }

    /// Returns whether any server notification or notice was attached to this stream.
    #[getter]
    fn has_notifications(&self) -> bool {
        !self.summary.lock().notifications.is_empty()
    }

    /// Non-fatal server notifications, GQL status notices, or PostgreSQL notices.
    #[getter]
    fn notifications(&self) -> Vec<PyQueryNotification> {
        self.summary
            .lock()
            .notifications
            .iter()
            .cloned()
            .map(PyQueryNotification::from)
            .collect()
    }

    /// Access to this stream's execution summary counters.
    #[getter]
    fn summary(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    /// Synchronously pulls the next chunk as a row-backed `ArrowStream`, or `None` when exhausted.
    fn next_chunk_sync(&self, py: Python<'_>) -> PyResult<Option<PyArrowStream>> {
        ensure_same_process(self.creator_pid, "NativeResultStream")?;
        if self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
            return Ok(None);
        }
        let result = py.detach(|| {
            get_tokio_runtime().block_on(pull_next_chunk_async(
                &self.inner,
                &self.state,
                &self.summary,
            ))
        });
        match result {
            Ok(Some(chunk)) => Ok(Some(PyArrowStream::from_result_chunk(chunk))),
            Ok(None) => Ok(None),
            Err(err) => Err(err.into_py_err()),
        }
    }

    /// Asynchronously pulls the next chunk as a row-backed `ArrowStream`, or `None` when exhausted.
    fn next_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeResultStream")?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        let summary = self.summary.clone();
        tokio_future_into_py(py, async move {
            pull_next_chunk_guarded(inner, state, summary).await
        })
    }

    /// Synchronously pulls the next chunk directly as a Python `list[dict]`, or `None` when exhausted.
    fn next_dicts_sync<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyList>>> {
        ensure_same_process(self.creator_pid, "NativeResultStream")?;
        if self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
            return Ok(None);
        }
        let result = py.detach(|| {
            get_tokio_runtime().block_on(pull_next_chunk_async(
                &self.inner,
                &self.state,
                &self.summary,
            ))
        });
        match result {
            Ok(Some(chunk)) => {
                let list = values::result_rows_to_py_dicts(&chunk.columns, &chunk.rows, py)?;
                Ok(Some(list))
            }
            Ok(None) => Ok(None),
            Err(err) => Err(err.into_py_err()),
        }
    }

    /// Asynchronously pulls the next chunk directly as a Python `list[dict]`, or `None` when exhausted.
    fn next_dicts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeResultStream")?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        let summary = self.summary.clone();
        tokio_future_into_py(py, async move {
            pull_next_dicts_guarded(inner, state, summary).await
        })
    }

    /// Synchronously closes the stream, discarding any unread server-side rows. Idempotent.
    fn close_sync(&self, py: Python<'_>) -> PyResult<()> {
        if self.creator_pid != std::process::id() {
            self.state.store(STREAM_STATE_CLOSED, Ordering::Release);
            std::mem::forget(self.inner.lock().take());
            return Ok(());
        }
        if self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
            return Ok(());
        }
        py.detach(|| {
            get_tokio_runtime().block_on(close_stream_async(
                &self.inner,
                &self.state,
                &self.summary,
                STREAM_STATE_CLOSED,
            ))
        })
        .map_err(StreamOpError::into_py_err)
    }

    /// Asynchronously closes the stream, discarding any unread server-side rows. Idempotent.
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if self.creator_pid != std::process::id() {
            self.state.store(STREAM_STATE_CLOSED, Ordering::Release);
            std::mem::forget(self.inner.lock().take());
            return tokio_future_into_py(py, async move { Ok(()) });
        }
        let inner = self.inner.clone();
        let state = self.state.clone();
        let summary = self.summary.clone();
        tokio_future_into_py(py, async move {
            let mut guard = StreamFutureGuard::new(inner.clone(), state.clone());
            let result = close_stream_async(&inner, &state, &summary, STREAM_STATE_CLOSED).await;
            guard.disarm();
            result.map_err(StreamOpError::into_py_err)
        })
    }

    /// Asynchronous close alias supporting `contextlib.aclosing`.
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.close(py)
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<PyArrowStream> {
        match self.next_chunk_sync(py)? {
            Some(chunk) => Ok(chunk),
            None => Err(PyStopIteration::new_err(())),
        }
    }

    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        ensure_same_process(self.creator_pid, "NativeResultStream")?;
        let inner = self.inner.clone();
        let state = self.state.clone();
        let summary = self.summary.clone();
        tokio_future_into_py(py, async move {
            match pull_next_chunk_guarded(inner, state, summary).await? {
                Some(chunk) => Ok(chunk),
                None => Err(PyStopAsyncIteration::new_err(())),
            }
        })
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<Bound<'_, PyAny>>,
        _exc_val: Option<Bound<'_, PyAny>>,
        _exc_tb: Option<Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        let has_exc = exc_type.is_some_and(|e| !e.is_none());
        let res = self.close_sync(py);
        if !has_exc {
            res?;
        }
        Ok(false)
    }

    fn __aenter__<'py>(slf: Py<Self>, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        tokio_future_into_py(py, async move { Ok(slf) })
    }

    #[pyo3(signature = (exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __aexit__<'py>(
        &self,
        py: Python<'py>,
        exc_type: Option<Bound<'py, PyAny>>,
        _exc_val: Option<Bound<'py, PyAny>>,
        _exc_tb: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.creator_pid != std::process::id() {
            self.state.store(STREAM_STATE_CLOSED, Ordering::Release);
            std::mem::forget(self.inner.lock().take());
            return tokio_future_into_py(py, async move { Ok(false) });
        }
        let has_exc = exc_type.is_some_and(|e| !e.is_none());
        let inner = self.inner.clone();
        let state = self.state.clone();
        let summary = self.summary.clone();
        tokio_future_into_py(py, async move {
            let mut guard = StreamFutureGuard::new(inner.clone(), state.clone());
            let result = close_stream_async(&inner, &state, &summary, STREAM_STATE_CLOSED).await;
            guard.disarm();
            if !has_exc {
                result.map_err(StreamOpError::into_py_err)?;
            }
            Ok(false)
        })
    }

    /// Marks this native stream so Python wrappers that already emit ResourceWarning do not duplicate it.
    fn _suppress_drop_warning(&self) {
        self.suppress_drop_warning.store(true, Ordering::Release);
    }

    /// Exports the stream via the Apache Arrow C Stream PyCapsule protocol with schema locking.
    ///
    /// Locks the Arrow schema from the first pulled chunk (or empty typed schema for 0-row
    /// streams) and reconciles subsequent chunks via `reconcile_batch_to_schema`.
    #[pyo3(signature = (requested_schema=None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
        ensure_same_process(self.creator_pid, "NativeResultStream")?;
        let _ = requested_schema;
        if self.consumed.swap(true, Ordering::SeqCst) {
            return Err(PyRuntimeError::new_err(
                "NativeResultStream ArrowArrayStream has already been consumed: the Apache Arrow C Data Interface specification enforces single-pass stream consumption.",
            ));
        }

        if self.state.load(Ordering::Acquire) != STREAM_STATE_ACTIVE {
            let schema = py.detach(|| self.empty_schema_for_stream())?;
            let ffi_stream = arrow_array::ffi_stream::FFI_ArrowArrayStream::new(Box::new(
                NativeArrowStreamReader::empty(schema),
            ));
            return pyo3::types::PyCapsule::new_with_value(py, ffi_stream, c"arrow_array_stream");
        }

        let first_chunk = py
            .detach(|| {
                get_tokio_runtime().block_on(pull_next_chunk_async(
                    &self.inner,
                    &self.state,
                    &self.summary,
                ))
            })
            .map_err(StreamOpError::into_py_err)?;

        let reader: Box<dyn arrow_array::RecordBatchReader + Send> = match first_chunk {
            Some(chunk) => {
                let batch = py
                    .detach(|| chunk.to_record_batch())
                    .map_err(errors::net_err_to_py)?;
                let schema = batch.schema();
                *self.locked_arrow_schema.lock() = Some(Arc::clone(&schema));
                Box::new(NativeArrowStreamReader::new(
                    schema,
                    Some(batch),
                    self.inner.clone(),
                    self.state.clone(),
                    self.summary.clone(),
                ))
            }
            None => {
                let schema = py.detach(|| self.empty_schema_for_stream())?;
                Box::new(NativeArrowStreamReader::empty(schema))
            }
        };

        let ffi_stream = arrow_array::ffi_stream::FFI_ArrowArrayStream::new(reader);
        pyo3::types::PyCapsule::new_with_value(py, ffi_stream, c"arrow_array_stream")
    }
}

/// Native thread-safe circuit breaker and backend router for Voyager sessions.
#[pyclass(name = "NativeCircuitRouter")]
pub struct PyNativeCircuitRouter {
    router: voyager_drivers::CircuitRouter,
}

#[pymethods]
impl PyNativeCircuitRouter {
    /// Creates a new `NativeCircuitRouter` with configurable failure threshold, cooldown, and success threshold.
    #[new]
    #[pyo3(signature = (failure_threshold=1, cooldown_seconds=30.0, success_threshold=1))]
    fn new(failure_threshold: u32, cooldown_seconds: f64, success_threshold: u32) -> Self {
        let config = voyager_drivers::CircuitConfig::new(
            failure_threshold,
            std::time::Duration::from_secs_f64(cooldown_seconds.max(0.0)),
        )
        .with_success_threshold(success_threshold);
        Self {
            router: voyager_drivers::CircuitRouter::new(config),
        }
    }

    /// Returns the current state of the circuit breaker ("closed", "open", "half_open").
    #[getter]
    fn state(&self) -> &'static str {
        self.router.state().as_str()
    }

    /// Determines the routing destination for an incoming query ("native", "fallback", "probe").
    fn route(&self) -> &'static str {
        self.router.route().as_str()
    }

    /// Returns `true` if the cooldown has elapsed and a trial probe should be executed.
    fn should_probe(&self) -> bool {
        self.router.should_probe()
    }

    /// Returns `true` if the query should be routed to the native engine or probed.
    fn should_route_native(&self) -> bool {
        self.router.should_route_native()
    }

    /// Records a query failure, tripping the circuit if transient and threshold reached.
    #[pyo3(signature = (is_transient=true))]
    fn record_failure(&self, is_transient: bool) {
        self.router.record_failure(is_transient);
    }

    /// Records a successful query execution, resetting failures or closing a half-open circuit.
    fn record_success(&self) {
        self.router.record_success();
    }

    /// Classifies an error message and records it, returning `true` if counted as transient.
    fn record_error(&self, error_msg: &str) -> bool {
        self.router.record_error(error_msg)
    }

    /// Manually trips the circuit breaker to `Open`.
    fn trip(&self) {
        self.router.trip();
    }

    /// Manually resets the circuit breaker to `Closed`.
    fn reset(&self) {
        self.router.reset();
    }

    /// Returns the current count of consecutive transient failures.
    #[getter]
    fn consecutive_failures(&self) -> u32 {
        self.router.consecutive_failures()
    }

    /// Returns the current count of consecutive successful probes.
    #[getter]
    fn consecutive_successes(&self) -> u32 {
        self.router.consecutive_successes()
    }

    /// Returns the configured failure threshold.
    #[getter]
    fn failure_threshold(&self) -> u32 {
        self.router.failure_threshold()
    }

    /// Returns the configured cooldown duration in seconds.
    #[getter]
    fn cooldown_seconds(&self) -> f64 {
        self.router.cooldown_seconds()
    }

    /// Returns the remaining cooldown duration in seconds if currently Open, or `None`.
    fn remaining_cooldown(&self) -> Option<f64> {
        self.router.remaining_cooldown().map(|d| d.as_secs_f64())
    }

    /// Returns an immutable telemetry snapshot dictionary of the circuit breaker metrics.
    fn snapshot<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let snap = self.router.snapshot();
        let dict = PyDict::new(py);
        dict.set_item("state", snap.state.as_str())?;
        dict.set_item("consecutive_failures", snap.consecutive_failures)?;
        dict.set_item("consecutive_successes", snap.consecutive_successes)?;
        dict.set_item("failure_threshold", snap.failure_threshold)?;
        dict.set_item("cooldown_seconds", snap.cooldown_seconds)?;
        dict.set_item(
            "remaining_cooldown_seconds",
            snap.remaining_cooldown_seconds,
        )?;
        Ok(dict)
    }

    /// Checks if an error string represents a query syntax, semantic, or constraint error.
    #[staticmethod]
    fn is_semantic_error(error_msg: &str) -> bool {
        voyager_drivers::is_semantic_error(error_msg)
    }

    /// Returns the registered diagnostic code for a semantic query error string, if any.
    #[staticmethod]
    fn semantic_error_code(error_msg: &str) -> Option<&'static str> {
        voyager_drivers::circuit::find_semantic_code(error_msg).map(|code| code.as_str())
    }

    /// Classifies a Python driver exception onto its registered diagnostic code.
    #[staticmethod]
    #[pyo3(signature = (mro_names, message, native_code=None, exc_code=None))]
    fn classify_exception(
        mro_names: Vec<String>,
        message: &str,
        native_code: Option<&str>,
        exc_code: Option<&str>,
    ) -> &'static str {
        let name_refs: Vec<&str> = mro_names.iter().map(|s| s.as_str()).collect();
        voyager_drivers::classify_driver_exception(&name_refs, message, native_code, exc_code)
            .as_str()
    }

    /// Classifies an error string as "semantic" or "transient".
    #[staticmethod]
    fn classify_error(error_msg: &str) -> &'static str {
        voyager_drivers::classify_error(error_msg).as_str()
    }

    fn __repr__(&self) -> String {
        format!(
            "NativeCircuitRouter(state='{}', failures={}, threshold={}, cooldown={:.2}s)",
            self.router.state().as_str(),
            self.router.consecutive_failures(),
            self.router.failure_threshold(),
            self.router.cooldown_seconds(),
        )
    }
}

/// Maps a Python field type annotation to a [`FieldType`].
///
/// `Optional[T]` and `T | None` map to the type of `T`; any other union maps to
/// [`FieldType::Any`]. Other annotations are named by their `__name__`.
fn annotation_field_type(ann: &Bound<'_, PyAny>) -> PyResult<FieldType> {
    annotation_field_type_depth(ann, 0)
}

fn annotation_field_type_depth(ann: &Bound<'_, PyAny>, depth: usize) -> PyResult<FieldType> {
    if depth > MAX_AST_DEPTH {
        return Err(make_voyager_err(
            voyager_ogm::ErrorCode::RecursionDepthExceeded,
            format!(
                "Maximum type annotation recursion depth exceeded ({MAX_AST_DEPTH}). Annotation is too deeply nested."
            ),
        ));
    }
    if ann.is_none() {
        return Ok(FieldType::Any);
    }
    if let Ok(s) = ann.cast::<PyString>() {
        let s = py_string_to_rust(s, "Schema field annotation")?;
        return Ok(FieldType::parse_str(&s));
    }
    let py = ann.py();
    let typing = py.import("typing")?;
    let origin = typing.call_method1("get_origin", (ann,))?;
    if !origin.is_none() {
        let is_union = origin.is(&typing.getattr("Union")?)
            || origin.is(&py.import("types")?.getattr("UnionType")?);
        if is_union {
            let none_type = py.None().bind(py).get_type();
            let args = typing.call_method1("get_args", (ann,))?;
            let mut members = Vec::new();
            for arg in args.try_iter()? {
                let arg = arg?;
                if !arg.is(&none_type) {
                    members.push(arg);
                }
            }
            return match members.as_slice() {
                [single] => annotation_field_type_depth(single, depth + 1),
                _ => Ok(FieldType::Any),
            };
        }
        if origin.is(&typing.getattr("Annotated")?) {
            let args = typing.call_method1("get_args", (ann,))?;
            if let Some(first) = args.try_iter()?.next() {
                return annotation_field_type_depth(&first?, depth + 1);
            }
        }
        if origin.hasattr("__name__")? {
            let origin_name: String = origin.getattr("__name__")?.extract()?;
            match origin_name.as_str() {
                "list" | "set" | "frozenset" => {
                    let args = typing.call_method1("get_args", (ann,))?;
                    let items: Vec<Bound<'_, PyAny>> =
                        args.try_iter()?.collect::<PyResult<Vec<_>>>()?;
                    if items.len() == 1 {
                        let inner = annotation_field_type_depth(&items[0], depth + 1)?;
                        return Ok(FieldType::List(Box::new(inner)));
                    }
                    return Ok(FieldType::List(Box::new(FieldType::Any)));
                }
                "tuple" => {
                    let args = typing.call_method1("get_args", (ann,))?;
                    let items: Vec<Bound<'_, PyAny>> =
                        args.try_iter()?.collect::<PyResult<Vec<_>>>()?;
                    if items.len() == 2 && items[1].is(py.Ellipsis()) {
                        let inner = annotation_field_type_depth(&items[0], depth + 1)?;
                        return Ok(FieldType::List(Box::new(inner)));
                    }
                    return Ok(FieldType::List(Box::new(FieldType::Any)));
                }
                "dict" => return Ok(FieldType::Map),
                _ => {}
            }
        }
    }
    if ann.hasattr("__name__")? {
        let s: String = schema_value_string(&ann.getattr("__name__")?, "Schema field annotation")?;
        return Ok(FieldType::parse_str(&s));
    }
    Ok(FieldType::Any)
}

fn parse_field_descriptor(name: &str, obj: &Bound<'_, PyAny>) -> PyResult<FieldDescriptor> {
    if let Ok(dict) = obj.cast::<PyDict>() {
        let field_name = if let Some(n) = dict.get_item("name")? {
            if n.is_none() {
                name.to_string()
            } else {
                let s: String = schema_value_string(&n, "Schema field name")?;
                if s.is_empty() { name.to_string() } else { s }
            }
        } else {
            name.to_string()
        };

        if field_name.is_empty() {
            return Err(PyValueError::new_err(
                "Field descriptor missing property name (key or 'name' attribute)",
            ));
        }

        let primary_key = dict
            .get_item("primary_key")?
            .and_then(|v| v.extract::<bool>().ok())
            .unwrap_or(false);

        let unique = dict
            .get_item("unique")?
            .and_then(|v| v.extract::<bool>().ok())
            .unwrap_or(primary_key);

        let nullable = dict
            .get_item("nullable")?
            .and_then(|v| v.extract::<bool>().ok())
            .unwrap_or(!primary_key);

        let nullable_explicit = match dict.get_item("nullable_explicit")? {
            Some(value) => value.extract::<Option<bool>>().unwrap_or(None),
            // Dictionaries written before inference only had `nullable`; a value
            // there was always an explicit request.
            None => dict
                .get_item("nullable")?
                .and_then(|v| v.extract::<bool>().ok()),
        };
        let nullable_inferred = nullable_explicit.is_none() && !nullable && !primary_key;

        let mut indexed = dict
            .get_item("indexed")?
            .or(dict.get_item("index")?)
            .and_then(|v| v.extract::<bool>().ok())
            .unwrap_or(false);

        let mut index_type = if let Some(it) = dict.get_item("index_type")? {
            if it.is_none() {
                if indexed {
                    Some(IndexType::BTree)
                } else {
                    None
                }
            } else {
                let it_str: String = schema_value_string(&it, "Schema index type")?;
                indexed = true;
                IndexType::parse_str(&it_str)
            }
        } else if indexed {
            Some(IndexType::BTree)
        } else {
            None
        };

        let mut field_type = if let Some(t) =
            dict.get_item("type")?.or(dict.get_item("field_type")?)
        {
            if let Ok(s) = t.cast::<PyString>() {
                FieldType::parse_str(&py_string_to_rust(s, "Schema field type")?)
            } else if t.hasattr("__name__")? {
                let s: String = schema_value_string(&t.getattr("__name__")?, "Schema field type")?;
                FieldType::parse_str(&s)
            } else {
                FieldType::Any
            }
        } else {
            FieldType::Any
        };
        if matches!(field_type, FieldType::List(ref inner) if matches!(inner.as_ref(), FieldType::Any))
            && let Some(et) = dict.get_item("element_type")?
            && !et.is_none()
        {
            let elem_str: String = schema_value_string(&et, "Schema element type")?;
            field_type = FieldType::List(Box::new(FieldType::parse_str(&elem_str)));
        }

        let default_value = if let Some(dv) = dict
            .get_item("default_value")?
            .or(dict.get_item("default")?)
        {
            if dv.is_none() {
                None
            } else {
                py_to_literal(&dv).ok()
            }
        } else {
            None
        };

        let mut vector_config = None;
        if index_type == Some(IndexType::Vector)
            || dict.contains("dimensions")?
            || dict.contains("vector_config")?
        {
            let dims: usize = if let Some(d) = dict.get_item("dimensions")? {
                if d.is_none() {
                    DEFAULT_VECTOR_DIMENSIONS
                } else {
                    match d.extract::<usize>() {
                        Ok(v) if v > 0 => v,
                        Ok(_) => {
                            return Err(PyValueError::new_err(
                                "Vector dimensions must be a positive integer greater than 0",
                            ));
                        }
                        Err(e) => {
                            return Err(PyValueError::new_err(format!(
                                "Invalid vector dimensions: expected positive integer, got: {e}"
                            )));
                        }
                    }
                }
            } else {
                DEFAULT_VECTOR_DIMENSIONS
            };
            let sim_str: String = if let Some(s) = dict.get_item("similarity")? {
                if let Ok(py_s) = s.cast::<PyString>() {
                    py_string_to_rust(py_s, "Schema similarity")?
                } else {
                    s.extract().unwrap_or_else(|_| "cosine".to_string())
                }
            } else {
                "cosine".to_string()
            };
            let similarity =
                VectorSimilarity::parse_str(&sim_str).unwrap_or(VectorSimilarity::Cosine);
            let idx_name: Option<String> = if let Some(n) = dict.get_item("index_name")? {
                schema_optional_string_value(&n, "Schema index name")?
            } else {
                None
            };
            indexed = true;
            index_type = Some(IndexType::Vector);
            let mut vec_cfg = VectorIndexConfig::new(dims, similarity);
            if let Some(name) = idx_name {
                vec_cfg = vec_cfg.with_index_name(name);
            }
            vector_config = Some(vec_cfg);
        }

        let description = if let Some(d) = dict.get_item("description")? {
            schema_optional_string_value(&d, "Schema field description")?
        } else {
            None
        };

        let mut field = FieldDescriptor::new(field_name, field_type)
            .with_nullable_flags(nullable, nullable_explicit, nullable_inferred)
            .with_primary_key_flag(primary_key)
            .with_unique_flag(unique)
            .with_indexed_and_type(indexed, index_type);
        field.default_value = default_value;
        if let Some(cfg) = vector_config {
            field = field.with_vector_config(cfg);
        }
        if let Some(desc) = description {
            field = field.with_description(desc);
        }
        Ok(field)
    } else {
        let field_name = if obj.hasattr("name")? {
            let n = obj.getattr("name")?;
            if n.is_none() {
                name.to_string()
            } else {
                let s: String = schema_value_string(&n, "Schema field name")?;
                if s.is_empty() { name.to_string() } else { s }
            }
        } else {
            name.to_string()
        };

        if field_name.is_empty() {
            return Err(PyValueError::new_err(
                "Field descriptor missing property name (key or 'name' attribute)",
            ));
        }

        let primary_key = if obj.hasattr("primary_key")? {
            obj.getattr("primary_key")?
                .extract::<bool>()
                .unwrap_or(false)
        } else {
            false
        };

        let unique = if obj.hasattr("unique")? {
            obj.getattr("unique")?.extract::<bool>().unwrap_or(false) || primary_key
        } else {
            primary_key
        };

        let mut indexed = if obj.hasattr("index")? {
            obj.getattr("index")?.extract::<bool>().unwrap_or(false)
        } else if obj.hasattr("indexed")? {
            obj.getattr("indexed")?.extract::<bool>().unwrap_or(false)
        } else {
            false
        };

        let nullable = if obj.hasattr("nullable")? {
            obj.getattr("nullable")?
                .extract::<bool>()
                .unwrap_or(!primary_key)
        } else {
            !primary_key
        };

        let nullable_explicit = if obj.hasattr("nullable_explicit")? {
            obj.getattr("nullable_explicit")?
                .extract::<Option<bool>>()
                .unwrap_or(None)
        } else if obj.hasattr("nullable")? {
            // Objects written before inference only had `nullable`; a value
            // there was always an explicit request.
            obj.getattr("nullable")?.extract::<bool>().ok()
        } else {
            None
        };
        let nullable_inferred = nullable_explicit.is_none() && !nullable && !primary_key;

        let mut index_type = if obj.hasattr("index_type")? {
            let it = obj.getattr("index_type")?;
            if it.is_none() {
                if indexed {
                    Some(IndexType::BTree)
                } else {
                    None
                }
            } else {
                let it_str: String = schema_value_string(&it, "Schema index type")?;
                indexed = true;
                IndexType::parse_str(&it_str)
            }
        } else if indexed {
            Some(IndexType::BTree)
        } else {
            None
        };

        let field_type = if obj.hasattr("type_annotation")? {
            annotation_field_type(&obj.getattr("type_annotation")?)?
        } else if obj.hasattr("type")? {
            let t = obj.getattr("type")?;
            if let Ok(s) = t.cast::<PyString>() {
                FieldType::parse_str(&py_string_to_rust(s, "Schema field type")?)
            } else {
                FieldType::Any
            }
        } else {
            FieldType::Any
        };

        let default_value = if obj.hasattr("default")? {
            let dv = obj.getattr("default")?;
            if dv.is_none() {
                None
            } else {
                py_to_literal(&dv).ok()
            }
        } else {
            None
        };

        let mut vector_config = None;
        if index_type == Some(IndexType::Vector)
            || obj.hasattr("dimensions")?
            || obj.hasattr("vector_config")?
        {
            let dims: usize = if obj.hasattr("dimensions")? {
                let d = obj.getattr("dimensions")?;
                if d.is_none() {
                    DEFAULT_VECTOR_DIMENSIONS
                } else {
                    match d.extract::<usize>() {
                        Ok(v) if v > 0 => v,
                        Ok(_) => {
                            return Err(PyValueError::new_err(
                                "Vector dimensions must be a positive integer greater than 0",
                            ));
                        }
                        Err(e) => {
                            return Err(PyValueError::new_err(format!(
                                "Invalid vector dimensions: expected positive integer, got: {e}"
                            )));
                        }
                    }
                }
            } else {
                DEFAULT_VECTOR_DIMENSIONS
            };
            let sim_str: String = if obj.hasattr("similarity")? {
                let s = obj.getattr("similarity")?;
                if s.is_none() {
                    "cosine".to_string()
                } else if let Ok(py_s) = s.cast::<PyString>() {
                    py_string_to_rust(py_s, "Schema similarity")?
                } else {
                    s.extract::<String>()
                        .unwrap_or_else(|_| "cosine".to_string())
                }
            } else {
                "cosine".to_string()
            };
            let similarity =
                VectorSimilarity::parse_str(&sim_str).unwrap_or(VectorSimilarity::Cosine);
            let idx_name: Option<String> = if obj.hasattr("index_name")? {
                let n = obj.getattr("index_name")?;
                schema_optional_string_value(&n, "Schema index name")?
            } else {
                None
            };
            indexed = true;
            index_type = Some(IndexType::Vector);
            let mut vec_cfg = VectorIndexConfig::new(dims, similarity);
            if let Some(name) = idx_name {
                vec_cfg = vec_cfg.with_index_name(name);
            }
            vector_config = Some(vec_cfg);
        }

        let description = if obj.hasattr("description")? {
            let d = obj.getattr("description")?;
            schema_optional_string_value(&d, "Schema field description")?
        } else {
            None
        };

        let mut field = FieldDescriptor::new(field_name, field_type)
            .with_nullable_flags(nullable, nullable_explicit, nullable_inferred)
            .with_primary_key_flag(primary_key)
            .with_unique_flag(unique)
            .with_indexed_and_type(indexed, index_type);
        field.default_value = default_value;
        if let Some(cfg) = vector_config {
            field = field.with_vector_config(cfg);
        }
        if let Some(desc) = description {
            field = field.with_description(desc);
        }
        Ok(field)
    }
}

fn field_descriptor_to_py<'py>(
    py: Python<'py>,
    field: &FieldDescriptor,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("name", &field.name)?;
    dict.set_item("type", field.field_type.as_str())?;
    if let Some(elem) = field.field_type.list_element_type() {
        dict.set_item("element_type", elem)?;
    }
    dict.set_item("nullable", field.nullable)?;
    dict.set_item("primary_key", field.primary_key)?;
    dict.set_item("unique", field.unique)?;
    dict.set_item("indexed", field.indexed)?;
    if let Some(it) = field.index_type {
        dict.set_item("index_type", it.as_str())?;
    } else {
        dict.set_item("index_type", py.None())?;
    }
    if let Some(ref dv) = field.default_value {
        dict.set_item("default_value", literal_to_py(dv, py)?)?;
    } else {
        dict.set_item("default_value", py.None())?;
    }
    if let Some(ref vc) = field.vector_config {
        dict.set_item("dimensions", vc.dimensions)?;
        dict.set_item("similarity", vc.similarity.as_str())?;
        if let Some(ref iname) = vc.index_name {
            dict.set_item("index_name", iname)?;
        } else {
            dict.set_item("index_name", py.None())?;
        }
    }
    if let Some(ref d) = field.description {
        dict.set_item("description", d)?;
    } else {
        dict.set_item("description", py.None())?;
    }
    Ok(dict)
}

fn node_schema_to_py<'py>(py: Python<'py>, node: &NodeSchema) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("name", &node.name)?;
    dict.set_item("labels", &node.labels)?;
    if let Some(ref d) = node.description {
        dict.set_item("description", d)?;
    } else {
        dict.set_item("description", py.None())?;
    }
    if let Some(ref pk) = node.primary_key {
        dict.set_item("primary_key", pk)?;
    } else {
        dict.set_item("primary_key", py.None())?;
    }
    let fields_dict = PyDict::new(py);
    for (k, v) in &node.fields {
        fields_dict.set_item(k, field_descriptor_to_py(py, v)?)?;
    }
    dict.set_item("fields", fields_dict)?;
    let ft_list = PyList::empty(py);
    for ft in &node.fulltext_indexes {
        let ft_dict = PyDict::new(py);
        ft_dict.set_item("name", &ft.name)?;
        ft_dict.set_item("properties", &ft.properties)?;
        if let Some(ref a) = ft.analyzer {
            ft_dict.set_item("analyzer", a)?;
        } else {
            ft_dict.set_item("analyzer", py.None())?;
        }
        ft_list.append(ft_dict)?;
    }
    dict.set_item("fulltext_indexes", ft_list)?;
    let declaration_list = PyList::empty(py);
    for declaration in &node.relationship_declarations {
        let item = PyDict::new(py);
        item.set_item("name", &declaration.name)?;
        item.set_item("rel_type", &declaration.rel_type)?;
        item.set_item(
            "direction",
            match declaration.direction {
                Direction::Outgoing => "outgoing",
                Direction::Incoming => "incoming",
                Direction::Undirected => "undirected",
            },
        )?;
        item.set_item("target_model", &declaration.target_model)?;
        if let Some(ref model) = declaration.relationship_model {
            item.set_item("relationship_model", model)?;
        } else {
            item.set_item("relationship_model", py.None())?;
        }
        declaration_list.append(item)?;
    }
    dict.set_item("relationship_declarations", declaration_list)?;
    Ok(dict)
}

fn parse_relationship_declaration(val: &Bound<'_, PyAny>) -> PyResult<RelationshipDeclaration> {
    if let Ok(dict) = val.cast::<PyDict>() {
        let name_item = dict.get_item("name")?.ok_or_else(|| {
            PyValueError::new_err("Missing required key 'name' in relationship declaration")
        })?;
        let name = schema_value_string(&name_item, "Relationship declaration name")?;
        let rel_type_item = dict
            .get_item("rel_type")?
            .or(dict.get_item("type_name")?)
            .or(dict.get_item("type")?)
            .ok_or_else(|| {
                PyValueError::new_err("Missing required key 'rel_type' in relationship declaration")
            })?;
        let rel_type = schema_value_string(&rel_type_item, "Relationship declaration type")?;
        let direction: String = match dict.get_item("direction")? {
            Some(v) => schema_optional_string_value(&v, "Relationship declaration direction")?
                .unwrap_or_else(|| "outgoing".to_string()),
            None => "outgoing".to_string(),
        };
        let direction = parse_direction(&direction)?;
        let target_item = dict
            .get_item("target_model")?
            .or(dict.get_item("target")?)
            .ok_or_else(|| {
                PyValueError::new_err(
                    "Missing required key 'target_model' in relationship declaration",
                )
            })?;
        let target_model = schema_value_string(&target_item, "Relationship declaration target")?;
        let relationship_model: Option<String> = match dict
            .get_item("relationship_model")?
            .or(dict.get_item("model")?)
        {
            Some(v) => schema_optional_string_value(&v, "Relationship declaration model")?,
            None => None,
        };
        let mut declaration = RelationshipDeclaration::new(name, rel_type, direction, target_model);
        if let Some(model) = relationship_model {
            declaration = declaration.with_relationship_model(model);
        }
        Ok(declaration)
    } else {
        let name = schema_value_string(&val.getattr("name")?, "Relationship declaration name")?;
        let rel_type = if val.hasattr("rel_type")? {
            schema_value_string(&val.getattr("rel_type")?, "Relationship declaration type")?
        } else {
            schema_value_string(&val.getattr("type_name")?, "Relationship declaration type")?
        };
        let direction: String = if val.hasattr("direction")? {
            schema_value_string(
                &val.getattr("direction")?,
                "Relationship declaration direction",
            )?
        } else {
            "outgoing".to_string()
        };
        let direction = parse_direction(&direction)?;
        let target_model = if val.hasattr("target_model")? {
            schema_value_string(
                &val.getattr("target_model")?,
                "Relationship declaration target",
            )?
        } else {
            schema_value_string(&val.getattr("target")?, "Relationship declaration target")?
        };
        let relationship_model: Option<String> = if val.hasattr("relationship_model")? {
            schema_optional_string_strict_value(
                &val.getattr("relationship_model")?,
                "Relationship declaration model",
            )?
        } else if val.hasattr("model")? {
            schema_optional_string_strict_value(
                &val.getattr("model")?,
                "Relationship declaration model",
            )?
        } else {
            None
        };
        let mut declaration = RelationshipDeclaration::new(name, rel_type, direction, target_model);
        if let Some(model) = relationship_model {
            declaration = declaration.with_relationship_model(model);
        }
        Ok(declaration)
    }
}

fn extract_relationship_declarations(
    obj: &Bound<'_, PyAny>,
) -> PyResult<Vec<RelationshipDeclaration>> {
    let mut out = Vec::new();
    if let Ok(list) = obj.cast::<PyList>() {
        for item in list {
            out.push(parse_relationship_declaration(&item)?);
        }
    } else if let Ok(tuple) = obj.cast::<PyTuple>() {
        for item in tuple {
            out.push(parse_relationship_declaration(&item)?);
        }
    }
    Ok(out)
}

fn relationship_schema_to_py<'py>(
    py: Python<'py>,
    rel: &RelationshipSchema,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("name", &rel.name)?;
    dict.set_item("type_name", &rel.type_name)?;
    if let Some(ref d) = rel.description {
        dict.set_item("description", d)?;
    } else {
        dict.set_item("description", py.None())?;
    }
    dict.set_item("source_labels", &rel.source_labels)?;
    dict.set_item("target_labels", &rel.target_labels)?;
    dict.set_item("directed", rel.directed)?;
    let fields_dict = PyDict::new(py);
    for (k, v) in &rel.fields {
        fields_dict.set_item(k, field_descriptor_to_py(py, v)?)?;
    }
    dict.set_item("fields", fields_dict)?;
    let ft_list = PyList::empty(py);
    for ft in &rel.fulltext_indexes {
        let ft_dict = PyDict::new(py);
        ft_dict.set_item("name", &ft.name)?;
        ft_dict.set_item("properties", &ft.properties)?;
        if let Some(ref a) = ft.analyzer {
            ft_dict.set_item("analyzer", a)?;
        } else {
            ft_dict.set_item("analyzer", py.None())?;
        }
        ft_list.append(ft_dict)?;
    }
    dict.set_item("fulltext_indexes", ft_list)?;
    Ok(dict)
}

fn parse_fulltext_index_config(val: &Bound<'_, PyAny>) -> PyResult<FullTextIndexConfig> {
    if let Ok(dict) = val.cast::<PyDict>() {
        let name: String = match dict.get_item("name")? {
            Some(v) => schema_optional_string_value(&v, "Fulltext index name")?.unwrap_or_default(),
            None => String::new(),
        };
        let properties: Vec<String> = match dict.get_item("properties")? {
            Some(p) => schema_string_or_list_value(&p, "Fulltext index properties")?,
            None => Vec::new(),
        };
        let analyzer: Option<String> = match dict.get_item("analyzer")? {
            Some(v) => schema_optional_string_value(&v, "Fulltext index analyzer")?,
            None => None,
        };
        let mut cfg = FullTextIndexConfig::new(name, properties);
        if let Some(a) = analyzer {
            cfg = cfg.with_analyzer(a);
        }
        Ok(cfg)
    } else {
        let name: String = if val.hasattr("name")? {
            schema_optional_string_strict_value(&val.getattr("name")?, "Fulltext index name")?
                .unwrap_or_default()
        } else {
            String::new()
        };
        let properties: Vec<String> = if val.hasattr("properties")? {
            schema_string_or_list_value(&val.getattr("properties")?, "Fulltext index properties")?
        } else {
            Vec::new()
        };
        let analyzer: Option<String> = if val.hasattr("analyzer")? {
            schema_optional_string_strict_value(
                &val.getattr("analyzer")?,
                "Fulltext index analyzer",
            )?
        } else {
            None
        };
        let mut cfg = FullTextIndexConfig::new(name, properties);
        if let Some(a) = analyzer {
            cfg = cfg.with_analyzer(a);
        }
        Ok(cfg)
    }
}

fn extract_fulltext_configs(obj: &Bound<'_, PyAny>) -> PyResult<Vec<FullTextIndexConfig>> {
    let mut out = Vec::new();
    if let Ok(list) = obj.cast::<PyList>() {
        for item in list {
            out.push(parse_fulltext_index_config(&item)?);
        }
    } else if let Ok(tuple) = obj.cast::<PyTuple>() {
        for item in tuple {
            out.push(parse_fulltext_index_config(&item)?);
        }
    }
    Ok(out)
}

fn extract_node_schema(obj: &Bound<'_, PyAny>) -> PyResult<NodeSchema> {
    if let Ok(dict) = obj.cast::<PyDict>() {
        let name_item = dict
            .get_item("name")?
            .ok_or_else(|| PyValueError::new_err("Missing required key 'name' in node schema"))?;
        let name = schema_value_string(&name_item, "Node schema name")?;
        let labels: Vec<String> = if let Some(l) = dict.get_item("labels")? {
            extract_utf8_string_list(&l, "Node schema label")?
        } else {
            vec![name.clone()]
        };
        let pk: Option<String> = match dict.get_item("primary_key")? {
            Some(v) => schema_optional_string_value(&v, "Node schema primary key")?,
            None => None,
        };
        let mut node = NodeSchema::new(name, labels);
        if let Some(f_obj) = dict.get_item("fields")? {
            if let Ok(f_dict) = f_obj.cast::<PyDict>() {
                for (k, v) in f_dict {
                    let field_name = schema_value_string(&k, "Node schema field key")?;
                    let desc = parse_field_descriptor(&field_name, &v)?;
                    node = node.with_field(desc);
                }
            } else if let Ok(f_list) = f_obj.cast::<PyList>() {
                for item in f_list {
                    let desc = parse_field_descriptor("", &item)?;
                    node = node.with_field(desc);
                }
            }
        }
        if let Some(pk_name) = pk {
            if let Some(f) = node.fields.get_mut(&pk_name) {
                f.primary_key = true;
                f.unique = true;
                f.nullable = false;
            }
            node.primary_key = Some(pk_name);
        }
        if let Some(ft_obj) = dict.get_item("fulltext_indexes")? {
            for cfg in extract_fulltext_configs(&ft_obj)? {
                node = node.with_fulltext_index(cfg);
            }
        }
        if let Some(decl_obj) = dict.get_item("relationship_declarations")? {
            for declaration in extract_relationship_declarations(&decl_obj)? {
                node = node.with_relationship_declaration(declaration);
            }
        }
        Ok(node)
    } else {
        let name: String = if obj.hasattr("__name__")? {
            schema_value_string(&obj.getattr("__name__")?, "Node schema name")?
        } else {
            return Err(PyTypeError::new_err(
                "Expected node class or schema dict with '__name__'",
            ));
        };
        let labels: Vec<String> = if obj.hasattr("__labels__")? {
            let l = obj.getattr("__labels__")?;
            if let Some(vec) = schema_sequence_strings(&l, "Node schema label")? {
                if vec.is_empty() {
                    vec![name.clone()]
                } else {
                    vec
                }
            } else {
                if let Ok(s) = l.cast::<PyString>() {
                    py_string_to_rust(s, "Node schema label")?;
                }
                vec![name.clone()]
            }
        } else {
            vec![name.clone()]
        };
        let mut node = NodeSchema::new(name, labels);
        if obj.hasattr("_schema_fields")? {
            let fields_any = obj.getattr("_schema_fields")?;
            if let Ok(fields_dict) = fields_any.cast::<PyDict>() {
                for (k, v) in fields_dict {
                    let field_name = schema_value_string(&k, "Node schema field key")?;
                    let desc = parse_field_descriptor(&field_name, &v)?;
                    node = node.with_field(desc);
                }
            }
        }
        if obj.hasattr("__fulltext_indexes__")? {
            let ft_obj = obj.getattr("__fulltext_indexes__")?;
            for cfg in extract_fulltext_configs(&ft_obj)? {
                node = node.with_fulltext_index(cfg);
            }
        }
        if obj.hasattr("_schema_relationships")? {
            let decl_obj = obj.getattr("_schema_relationships")?;
            if let Ok(values) = decl_obj.call_method0("values")
                && let Ok(iterator) = values.try_iter()
            {
                for item in iterator.flatten() {
                    // Relationship descriptors expose ``to_declaration()``;
                    // plain schema dicts are parsed directly.
                    let declaration = if item.hasattr("to_declaration")? {
                        item.call_method0("to_declaration")?
                    } else {
                        item
                    };
                    node = node.with_relationship_declaration(parse_relationship_declaration(
                        &declaration,
                    )?);
                }
            }
        }
        Ok(node)
    }
}

fn extract_rel_schema(obj: &Bound<'_, PyAny>) -> PyResult<RelationshipSchema> {
    if let Ok(dict) = obj.cast::<PyDict>() {
        let name_item = dict.get_item("name")?.ok_or_else(|| {
            PyValueError::new_err("Missing required key 'name' in relationship schema")
        })?;
        let name = schema_value_string(&name_item, "Relationship schema name")?;
        let type_name: String = if let Some(t) = dict
            .get_item("type_name")?
            .or(dict.get_item("type_")?)
            .or(dict.get_item("type")?)
        {
            schema_value_string(&t, "Relationship schema type name")?
        } else {
            name.to_ascii_uppercase()
        };
        let source_labels: Vec<String> = match dict
            .get_item("source_labels")?
            .or(dict.get_item("from_labels")?)
        {
            Some(v) if !v.is_none() => {
                match schema_sequence_strings(&v, "Relationship schema label")? {
                    Some(vec) => vec,
                    None => {
                        if let Ok(s) = v.cast::<PyString>() {
                            py_string_to_rust(s, "Relationship schema label")?;
                        }
                        Vec::new()
                    }
                }
            }
            _ => Vec::new(),
        };
        let target_labels: Vec<String> = match dict
            .get_item("target_labels")?
            .or(dict.get_item("to_labels")?)
        {
            Some(v) if !v.is_none() => {
                match schema_sequence_strings(&v, "Relationship schema label")? {
                    Some(vec) => vec,
                    None => {
                        if let Ok(s) = v.cast::<PyString>() {
                            py_string_to_rust(s, "Relationship schema label")?;
                        }
                        Vec::new()
                    }
                }
            }
            _ => Vec::new(),
        };
        let directed: bool = dict
            .get_item("directed")?
            .and_then(|v| v.extract::<bool>().ok())
            .unwrap_or(true);
        let mut rel = RelationshipSchema::new(name, type_name)
            .with_endpoints(source_labels, target_labels)
            .directed(directed);
        if let Some(f_obj) = dict.get_item("fields")? {
            if let Ok(f_dict) = f_obj.cast::<PyDict>() {
                for (k, v) in f_dict {
                    let field_name = schema_value_string(&k, "Relationship schema field key")?;
                    let desc = parse_field_descriptor(&field_name, &v)?;
                    rel = rel.with_field(desc);
                }
            } else if let Ok(f_list) = f_obj.cast::<PyList>() {
                for item in f_list {
                    let desc = parse_field_descriptor("", &item)?;
                    rel = rel.with_field(desc);
                }
            }
        }
        if let Some(ft_obj) = dict.get_item("fulltext_indexes")? {
            for cfg in extract_fulltext_configs(&ft_obj)? {
                rel = rel.with_fulltext_index(cfg);
            }
        }
        Ok(rel)
    } else {
        let name: String = if obj.hasattr("__name__")? {
            schema_value_string(&obj.getattr("__name__")?, "Relationship schema name")?
        } else {
            return Err(PyTypeError::new_err(
                "Expected relationship class or schema dict with '__name__'",
            ));
        };
        let type_name: String = if obj.hasattr("__type__")? {
            let t =
                schema_value_string(&obj.getattr("__type__")?, "Relationship schema type name")?;
            if t.is_empty() {
                name.to_ascii_uppercase()
            } else {
                t
            }
        } else {
            name.to_ascii_uppercase()
        };
        let source_labels: Vec<String> = if obj.hasattr("__source_labels__")? {
            let value = obj.getattr("__source_labels__")?;
            match schema_sequence_strings(&value, "Relationship schema label")? {
                Some(vec) => vec,
                None => {
                    if let Ok(s) = value.cast::<PyString>() {
                        py_string_to_rust(s, "Relationship schema label")?;
                    }
                    Vec::new()
                }
            }
        } else {
            vec![]
        };
        let target_labels: Vec<String> = if obj.hasattr("__target_labels__")? {
            let value = obj.getattr("__target_labels__")?;
            match schema_sequence_strings(&value, "Relationship schema label")? {
                Some(vec) => vec,
                None => {
                    if let Ok(s) = value.cast::<PyString>() {
                        py_string_to_rust(s, "Relationship schema label")?;
                    }
                    Vec::new()
                }
            }
        } else {
            vec![]
        };
        let mut rel =
            RelationshipSchema::new(name, type_name).with_endpoints(source_labels, target_labels);
        if obj.hasattr("_schema_fields")? {
            let fields_any = obj.getattr("_schema_fields")?;
            if let Ok(fields_dict) = fields_any.cast::<PyDict>() {
                for (k, v) in fields_dict {
                    let field_name = schema_value_string(&k, "Relationship schema field key")?;
                    let desc = parse_field_descriptor(&field_name, &v)?;
                    rel = rel.with_field(desc);
                }
            }
        }
        if obj.hasattr("__fulltext_indexes__")? {
            let ft_obj = obj.getattr("__fulltext_indexes__")?;
            for cfg in extract_fulltext_configs(&ft_obj)? {
                rel = rel.with_fulltext_index(cfg);
            }
        }
        Ok(rel)
    }
}

/// A model selected by resolving a graph element's label set against declared signatures.
#[pyclass(
    name = "ModelBinding",
    module = "voyager_ogm._voyager_rs",
    skip_from_py_object
)]
#[derive(Debug, Clone)]
pub struct PyModelBinding {
    /// Unique model identity when the source carries one.
    #[pyo3(get)]
    pub model_id: Option<String>,
    /// Declared model name.
    #[pyo3(get)]
    pub name: String,
    /// Declared required-signature labels in declaration order.
    #[pyo3(get)]
    pub labels: Vec<String>,
    /// Declared primary key property, if any.
    #[pyo3(get)]
    pub primary_key: Option<String>,
}

impl From<ModelBinding> for PyModelBinding {
    fn from(binding: ModelBinding) -> Self {
        Self {
            model_id: binding.model_id,
            name: binding.name,
            labels: binding.labels,
            primary_key: binding.primary_key,
        }
    }
}

#[pymethods]
impl PyModelBinding {
    /// Returns the storage label (the first declared label), if any.
    fn storage_label(&self) -> Option<&str> {
        self.labels.first().map(String::as_str)
    }

    fn __repr__(&self) -> String {
        format!(
            "ModelBinding(model_id={:?}, name={:?}, labels={:?}, primary_key={:?})",
            self.model_id, self.name, self.labels, self.primary_key
        )
    }
}

enum RegistryStorage {
    Owned(Arc<SchemaRegistry>),
    Global,
}

/// Centralized, thread-safe Native Schema Registry and metadata storage.
#[pyclass(name = "NativeSchemaRegistry")]
pub struct PyNativeSchemaRegistry {
    storage: RegistryStorage,
}

impl PyNativeSchemaRegistry {
    fn registry(&self) -> &SchemaRegistry {
        match &self.storage {
            RegistryStorage::Owned(r) => r.as_ref(),
            RegistryStorage::Global => global_schema_registry(),
        }
    }

    fn build_node_schema(
        name: String,
        labels: Vec<String>,
        fields: &Bound<'_, PyAny>,
        primary_key: Option<String>,
        fulltext_indexes: Option<&Bound<'_, PyAny>>,
        relationship_declarations: Option<&Bound<'_, PyAny>>,
        description: Option<String>,
    ) -> PyResult<NodeSchema> {
        let mut node_schema = NodeSchema::new(name, labels);
        if let Some(desc) = description {
            node_schema = node_schema.with_description(desc);
        }
        if let Ok(dict) = fields.cast::<PyDict>() {
            for (k, v) in dict {
                let field_name = schema_value_string(&k, "Node schema field key")?;
                let desc = parse_field_descriptor(&field_name, &v)?;
                node_schema = node_schema.with_field(desc);
            }
        } else if let Ok(list) = fields.cast::<PyList>() {
            for item in list {
                let desc = parse_field_descriptor("", &item)?;
                node_schema = node_schema.with_field(desc);
            }
        } else {
            return Err(PyTypeError::new_err("fields must be a dict or list"));
        }

        if let Some(pk) = primary_key {
            if let Some(f) = node_schema.fields.get_mut(&pk) {
                f.primary_key = true;
                f.unique = true;
                f.nullable = false;
            }
            node_schema.primary_key = Some(pk);
        }

        if let Some(ft_any) = fulltext_indexes {
            for cfg in extract_fulltext_configs(ft_any)? {
                node_schema = node_schema.with_fulltext_index(cfg);
            }
        }

        if let Some(decl_any) = relationship_declarations {
            for declaration in extract_relationship_declarations(decl_any)? {
                node_schema = node_schema.with_relationship_declaration(declaration);
            }
        }

        Ok(node_schema)
    }

    fn build_relationship_schema(
        name: String,
        type_name: String,
        endpoints: (Option<Vec<String>>, Option<Vec<String>>),
        fields: Option<&Bound<'_, PyAny>>,
        directed: bool,
        fulltext_indexes: Option<&Bound<'_, PyAny>>,
        description: Option<String>,
    ) -> PyResult<RelationshipSchema> {
        let mut rel_schema = RelationshipSchema::new(name, type_name).directed(directed);
        if let Some(desc) = description {
            rel_schema = rel_schema.with_description(desc);
        }
        if let (Some(src), Some(tgt)) = endpoints {
            rel_schema = rel_schema.with_endpoints(src, tgt);
        }
        if let Some(fields_any) = fields {
            if let Ok(dict) = fields_any.cast::<PyDict>() {
                for (k, v) in dict {
                    let field_name = schema_value_string(&k, "Relationship schema field key")?;
                    let desc = parse_field_descriptor(&field_name, &v)?;
                    rel_schema = rel_schema.with_field(desc);
                }
            } else if let Ok(list) = fields_any.cast::<PyList>() {
                for item in list {
                    let desc = parse_field_descriptor("", &item)?;
                    rel_schema = rel_schema.with_field(desc);
                }
            }
        }

        if let Some(ft_any) = fulltext_indexes {
            for cfg in extract_fulltext_configs(ft_any)? {
                rel_schema = rel_schema.with_fulltext_index(cfg);
            }
        }

        Ok(rel_schema)
    }
}

#[pymethods]
impl PyNativeSchemaRegistry {
    #[new]
    fn new() -> Self {
        Self {
            storage: RegistryStorage::Owned(Arc::new(SchemaRegistry::new())),
        }
    }

    /// Accesses the global singleton schema registry.
    #[staticmethod]
    fn global_registry() -> Self {
        Self {
            storage: RegistryStorage::Global,
        }
    }

    /// Alias for `global_registry()`.
    #[staticmethod]
    fn global_() -> Self {
        Self::global_registry()
    }

    /// Registers a node schema with labels, fields, and optional primary key.
    #[pyo3(signature = (name, labels, fields, primary_key=None, fulltext_indexes=None, description=None))]
    fn register_node(
        &self,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
        #[pyo3(from_py_with = extract_schema_string_list)] labels: Vec<String>,
        fields: &Bound<'_, PyAny>,
        #[pyo3(from_py_with = extract_schema_optional_string)] primary_key: Option<String>,
        fulltext_indexes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_schema_optional_string)] description: Option<String>,
    ) -> PyResult<()> {
        let node_schema = Self::build_node_schema(
            name,
            labels,
            fields,
            primary_key,
            fulltext_indexes,
            None,
            description,
        )?;
        self.registry()
            .register_node(node_schema)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Registers a node schema under a unique model identity.
    ///
    /// The primary key is derived from the field descriptors.
    #[pyo3(signature = (model_id, name, labels, fields, fulltext_indexes=None, description=None))]
    fn register_node_with_identity(
        &self,
        #[pyo3(from_py_with = extract_schema_string)] model_id: String,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
        #[pyo3(from_py_with = extract_schema_string_list)] labels: Vec<String>,
        fields: &Bound<'_, PyAny>,
        fulltext_indexes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_schema_optional_string)] description: Option<String>,
    ) -> PyResult<()> {
        let node_schema = Self::build_node_schema(
            name,
            labels,
            fields,
            None,
            fulltext_indexes,
            None,
            description,
        )?;
        self.registry()
            .register_node_with_id(model_id, node_schema)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Adds declarative relationship navigation attributes to a registered node.
    ///
    /// Node models register first and then attach their relationship
    /// declarations, so the node registration argument list stays unchanged.
    fn register_relationship_declarations(
        &self,
        #[pyo3(from_py_with = extract_schema_string)] model_name_or_id: String,
        declarations: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let declarations = extract_relationship_declarations(declarations)?;
        self.registry()
            .add_relationship_declarations(&model_name_or_id, declarations)
            .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Registers a node schema from a dictionary specification.
    fn register_node_schema(&self, schema: &Bound<'_, PyAny>) -> PyResult<()> {
        if let Ok(dict) = schema.cast::<PyDict>() {
            let name_item = dict.get_item("name")?.ok_or_else(|| {
                PyValueError::new_err("Missing required key 'name' in node schema")
            })?;
            let name = schema_value_string(&name_item, "Node schema name")?;
            let labels: Vec<String> = if let Some(l) = dict.get_item("labels")? {
                extract_utf8_string_list(&l, "Node schema label")?
            } else {
                vec![name.clone()]
            };
            let pk: Option<String> = match dict.get_item("primary_key")? {
                Some(v) => schema_optional_string_value(&v, "Node schema primary key")?,
                None => None,
            };
            let empty_dict = PyDict::new(schema.py());
            let fields_obj = if let Some(f) = dict.get_item("fields")? {
                f
            } else {
                empty_dict.into_any()
            };
            let ft_obj = dict.get_item("fulltext_indexes")?;
            let description: Option<String> = match dict.get_item("description")? {
                Some(v) => schema_optional_string_value(&v, "Node schema description")?,
                None => None,
            };
            let decl_obj = dict.get_item("relationship_declarations")?;
            let node_schema = Self::build_node_schema(
                name,
                labels,
                &fields_obj,
                pk,
                ft_obj.as_ref(),
                decl_obj.as_ref(),
                description,
            )?;
            self.registry()
                .register_node(node_schema)
                .map_err(errors::core_err_to_py)?;
            Ok(())
        } else {
            Err(PyTypeError::new_err("schema must be a dict"))
        }
    }

    /// Registers a relationship schema with endpoints, fields, and direction.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (name, type_name, source_labels=None, target_labels=None, fields=None, directed=true, fulltext_indexes=None, model_id=None, description=None))]
    fn register_relationship(
        &self,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
        #[pyo3(from_py_with = extract_schema_string)] type_name: String,
        #[pyo3(from_py_with = extract_schema_optional_string_list)] source_labels: Option<
            Vec<String>,
        >,
        #[pyo3(from_py_with = extract_schema_optional_string_list)] target_labels: Option<
            Vec<String>,
        >,
        fields: Option<&Bound<'_, PyAny>>,
        directed: bool,
        fulltext_indexes: Option<&Bound<'_, PyAny>>,
        #[pyo3(from_py_with = extract_schema_optional_string)] model_id: Option<String>,
        #[pyo3(from_py_with = extract_schema_optional_string)] description: Option<String>,
    ) -> PyResult<()> {
        let rel_schema = Self::build_relationship_schema(
            name,
            type_name,
            (source_labels, target_labels),
            fields,
            directed,
            fulltext_indexes,
            description,
        )?;
        let registry = self.registry();
        if let Some(model_id) = model_id {
            registry.register_relationship_with_id(model_id, rel_schema)
        } else {
            registry.register_relationship(rel_schema)
        }
        .map_err(errors::core_err_to_py)?;
        Ok(())
    }

    /// Registers a relationship schema from a dictionary specification.
    fn register_relationship_schema(&self, schema: &Bound<'_, PyAny>) -> PyResult<()> {
        if let Ok(dict) = schema.cast::<PyDict>() {
            let name_item = dict.get_item("name")?.ok_or_else(|| {
                PyValueError::new_err("Missing required key 'name' in relationship schema")
            })?;
            let name = schema_value_string(&name_item, "Relationship schema name")?;
            let type_name: String = if let Some(t) = dict
                .get_item("type_name")?
                .or(dict.get_item("type_")?)
                .or(dict.get_item("type")?)
            {
                schema_value_string(&t, "Relationship schema type name")?
            } else {
                name.to_ascii_uppercase()
            };
            let source_labels: Option<Vec<String>> = match dict
                .get_item("source_labels")?
                .or(dict.get_item("from_labels")?)
            {
                Some(v) => schema_optional_string_list_value(&v, "Relationship schema label")?,
                None => None,
            };
            let target_labels: Option<Vec<String>> = match dict
                .get_item("target_labels")?
                .or(dict.get_item("to_labels")?)
            {
                Some(v) => schema_optional_string_list_value(&v, "Relationship schema label")?,
                None => None,
            };
            let directed: bool = dict
                .get_item("directed")?
                .and_then(|v| v.extract::<bool>().ok())
                .unwrap_or(true);
            let fields_obj = dict.get_item("fields")?;
            let ft_obj = dict.get_item("fulltext_indexes")?;
            let model_id: Option<String> = match dict.get_item("model_id")? {
                Some(v) => schema_optional_string_value(&v, "Relationship schema model id")?,
                None => None,
            };
            let description: Option<String> = match dict.get_item("description")? {
                Some(v) => schema_optional_string_value(&v, "Relationship schema description")?,
                None => None,
            };
            self.register_relationship(
                name,
                type_name,
                source_labels,
                target_labels,
                fields_obj.as_ref(),
                directed,
                ft_obj.as_ref(),
                model_id,
                description,
            )
        } else {
            Err(PyTypeError::new_err("schema must be a dict"))
        }
    }

    /// Retrieves a node schema by model identity or bare class name.
    ///
    /// When a bare class name is shared by several registrations, the most
    /// recently registered schema is returned.
    fn get_node<'py>(
        &self,
        py: Python<'py>,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(node) = self.registry().get_node(&name) {
            Ok(Some(node_schema_to_py(py, &node)?))
        } else {
            Ok(None)
        }
    }

    /// Returns the primary key property name for a node or relationship model.
    ///
    /// The value is derived by the native schema from the field descriptors.
    fn primary_key_for(
        &self,
        #[pyo3(from_py_with = extract_schema_string)] model_id: String,
    ) -> Option<String> {
        self.registry().primary_key_for(&model_id)
    }

    /// Resolves the MERGE key property names for a node or relationship model.
    ///
    /// `supplied` lists the property names present on the instance and
    /// `defaulted` lists the subset that only carries a declared default.
    fn merge_key_for(
        &self,
        #[pyo3(from_py_with = extract_schema_string)] model_id: String,
        #[pyo3(from_py_with = extract_schema_string_list)] supplied: Vec<String>,
        #[pyo3(from_py_with = extract_schema_string_list)] defaulted: Vec<String>,
    ) -> Option<Vec<String>> {
        self.registry()
            .merge_key_for(&model_id, &supplied, &defaulted)
    }

    /// Retrieves a node schema by primary label.
    fn get_node_by_label<'py>(
        &self,
        py: Python<'py>,
        #[pyo3(from_py_with = extract_schema_string)] label: String,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(node) = self.registry().get_node_by_label(&label) {
            Ok(Some(node_schema_to_py(py, &node)?))
        } else {
            Ok(None)
        }
    }

    /// Resolves a loaded label set to the model with the largest matching signature.
    ///
    /// Returns ``None`` for an unmapped label set and raises ``AmbiguousModelError``
    /// when two or more models tie on signature size.
    fn resolve_signature(
        &self,
        #[pyo3(from_py_with = extract_schema_string_list)] labels: Vec<String>,
    ) -> PyResult<Option<PyModelBinding>> {
        let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        self.registry()
            .resolve_signature(&label_refs)
            .map(|binding| binding.map(PyModelBinding::from))
            .map_err(errors::core_err_to_py)
    }

    /// Retrieves a relationship schema by model name.
    fn get_relationship<'py>(
        &self,
        py: Python<'py>,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(rel) = self.registry().get_relationship(&name) {
            Ok(Some(relationship_schema_to_py(py, &rel)?))
        } else {
            Ok(None)
        }
    }

    /// Retrieves a relationship schema by graph relationship type (case-insensitive).
    fn get_relationship_by_type<'py>(
        &self,
        py: Python<'py>,
        #[pyo3(from_py_with = extract_schema_string)] type_name: String,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(rel) = self.registry().get_relationship_by_type(&type_name) {
            Ok(Some(relationship_schema_to_py(py, &rel)?))
        } else {
            Ok(None)
        }
    }

    /// Checks if a node schema is registered by name.
    fn has_node(&self, #[pyo3(from_py_with = extract_schema_string)] name: String) -> bool {
        self.registry().has_node(&name)
    }

    /// Checks if a relationship schema is registered by name.
    fn has_relationship(&self, #[pyo3(from_py_with = extract_schema_string)] name: String) -> bool {
        self.registry().has_relationship(&name)
    }

    /// Removes a node schema by model name, returning it if present.
    fn remove_node<'py>(
        &self,
        py: Python<'py>,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(node) = self.registry().remove_node(&name) {
            Ok(Some(node_schema_to_py(py, &node)?))
        } else {
            Ok(None)
        }
    }

    /// Removes a relationship schema by model name, returning it if present.
    fn remove_relationship<'py>(
        &self,
        py: Python<'py>,
        #[pyo3(from_py_with = extract_schema_string)] name: String,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        if let Some(rel) = self.registry().remove_relationship(&name) {
            Ok(Some(relationship_schema_to_py(py, &rel)?))
        } else {
            Ok(None)
        }
    }

    /// Returns a list of all registered node schemas as dictionaries.
    fn node_schemas<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for n in self.registry().node_schemas() {
            list.append(node_schema_to_py(py, &n)?)?;
        }
        Ok(list)
    }

    /// Returns a list of all registered relationship schemas as dictionaries.
    fn relationship_schemas<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for r in self.registry().relationship_schemas() {
            list.append(relationship_schema_to_py(py, &r)?)?;
        }
        Ok(list)
    }

    /// Clears all schemas from the registry.
    fn clear(&self) {
        self.registry().clear();
    }

    /// Serializes all registered schemas to a JSON string.
    fn to_json(&self) -> PyResult<String> {
        self.registry().to_json().map_err(errors::core_err_to_py)
    }

    /// Exports all registered schemas as a Schema Spec v1 [`SchemaDocument`] JSON string.
    #[pyo3(signature = (extras_json=None))]
    fn to_schema_document_json(&self, extras_json: Option<&str>) -> PyResult<String> {
        let extras: std::collections::BTreeMap<String, DeclaredModelExtras> =
            if let Some(raw) = extras_json {
                serde_json::from_str(raw).map_err(|e| {
                    errors::core_err_to_py(voyager_ogm::Error::InvalidSchema(format!(
                        "Invalid schema extras JSON: {e}"
                    )))
                })?
            } else {
                std::collections::BTreeMap::new()
            };
        let doc = SchemaDocument::from_registry_with_extras(self.registry(), &extras);
        doc.to_json_string().map_err(errors::core_err_to_py)
    }

    /// Deserializes and restores schemas from a JSON string into this registry.
    #[allow(clippy::wrong_self_convention)]
    fn from_json(&self, json_str: &str) -> PyResult<()> {
        self.registry()
            .from_json(json_str)
            .map_err(errors::core_err_to_py)
    }

    /// Deserializes and restores schemas from a JSON string into this registry.
    fn load_json(&self, json_str: &str) -> PyResult<()> {
        self.from_json(json_str)
    }

    /// Returns the total count of registered schemas.
    fn __len__(&self) -> usize {
        self.registry().len()
    }

    /// Generates openCypher constraint and index creation statements.
    #[pyo3(signature = (include_type_constraints=false, model_name=None))]
    fn generate_cypher_ddl(
        &self,
        include_type_constraints: bool,
        model_name: Option<&str>,
    ) -> PyResult<Vec<String>> {
        if let Some(name) = model_name {
            if let Some(stmts) = self
                .registry()
                .generate_node_cypher_ddl(name, include_type_constraints)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            if let Some(stmts) = self
                .registry()
                .generate_rel_cypher_ddl(name, include_type_constraints)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            Err(PyValueError::new_err(format!(
                "No node or relationship registered with name '{name}'"
            )))
        } else {
            self.registry()
                .generate_cypher_ddl(include_type_constraints)
                .map_err(to_py_schema_err)
        }
    }

    /// Generates openCypher DROP statements.
    #[pyo3(signature = (include_type_constraints=false, model_name=None))]
    fn generate_cypher_drop_ddl(
        &self,
        include_type_constraints: bool,
        model_name: Option<&str>,
    ) -> PyResult<Vec<String>> {
        if let Some(name) = model_name {
            if let Some(stmts) = self
                .registry()
                .generate_node_cypher_drop_ddl(name, include_type_constraints)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            if let Some(stmts) = self
                .registry()
                .generate_rel_cypher_drop_ddl(name, include_type_constraints)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            Err(PyValueError::new_err(format!(
                "No node or relationship registered with name '{name}'"
            )))
        } else {
            self.registry()
                .generate_cypher_drop_ddl(include_type_constraints)
                .map_err(to_py_schema_err)
        }
    }

    /// Generates native Memgraph DDL statements (constraints and indexes).
    #[pyo3(signature = (model_name=None))]
    fn generate_memgraph_ddl(&self, model_name: Option<&str>) -> PyResult<Vec<String>> {
        if let Some(name) = model_name {
            if let Some(stmts) = self
                .registry()
                .generate_node_memgraph_ddl(name)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            if let Some(stmts) = self
                .registry()
                .generate_rel_memgraph_ddl(name)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            Err(PyValueError::new_err(format!(
                "No node or relationship registered with name '{name}'"
            )))
        } else {
            self.registry()
                .generate_memgraph_ddl()
                .map_err(to_py_schema_err)
        }
    }

    /// Generates native Memgraph DROP statements (constraints and indexes).
    #[pyo3(signature = (model_name=None))]
    fn generate_memgraph_drop_ddl(&self, model_name: Option<&str>) -> PyResult<Vec<String>> {
        if let Some(name) = model_name {
            if let Some(stmts) = self
                .registry()
                .generate_node_memgraph_drop_ddl(name)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            if let Some(stmts) = self
                .registry()
                .generate_rel_memgraph_drop_ddl(name)
                .map_err(to_py_schema_err)?
            {
                return Ok(stmts);
            }
            Err(PyValueError::new_err(format!(
                "No node or relationship registered with name '{name}'"
            )))
        } else {
            self.registry()
                .generate_memgraph_drop_ddl()
                .map_err(to_py_schema_err)
        }
    }

    /// Emits an ISO GQL `CREATE GRAPH TYPE <name> AS { ... }` DDL statement.
    #[pyo3(signature = (graph_type_name, model_names=None))]
    fn generate_gql_graph_type_ddl(
        &self,
        graph_type_name: &str,
        model_names: Option<Vec<String>>,
    ) -> PyResult<String> {
        if let Some(names) = model_names {
            let str_names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            self.registry()
                .generate_gql_graph_type_ddl_for(graph_type_name, &str_names)
                .map_err(to_py_schema_err)
        } else {
            self.registry()
                .generate_gql_graph_type_ddl(graph_type_name)
                .map_err(to_py_schema_err)
        }
    }

    /// Emits an experimental ISO GQL `ALTER CURRENT GRAPH TYPE ADD NODE TYPE` DDL statement.
    fn generate_gql_alter_node_ddl(&self, node_name: &str) -> PyResult<Option<String>> {
        self.registry()
            .generate_gql_alter_node_ddl(node_name)
            .map_err(to_py_schema_err)
    }

    /// Emits an experimental ISO GQL `ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE` DDL statement.
    #[pyo3(signature = (rel_name, source_label=None, target_label=None))]
    fn generate_gql_alter_rel_ddl(
        &self,
        rel_name: &str,
        source_label: Option<&str>,
        target_label: Option<&str>,
    ) -> PyResult<Option<String>> {
        self.registry()
            .generate_gql_alter_rel_ddl(rel_name, source_label, target_label)
            .map_err(to_py_schema_err)
    }

    /// Emits an ISO GQL `DROP GRAPH TYPE` DDL statement.
    fn generate_gql_drop_graph_type_ddl(&self, graph_type_name: &str) -> PyResult<String> {
        self.registry()
            .generate_gql_drop_graph_type_ddl(graph_type_name)
            .map_err(to_py_schema_err)
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` DDL statement.
    #[pyo3(signature = (graph_name, model_names=None, dialect="postgres"))]
    fn generate_pgq_ddl(
        &self,
        graph_name: &str,
        model_names: Option<Vec<String>>,
        dialect: &str,
    ) -> PyResult<String> {
        if let Some(names) = model_names {
            let str_names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            self.registry()
                .generate_pgq_ddl_for_with_dialect(graph_name, &str_names, dialect)
                .map_err(to_py_schema_err)
        } else {
            self.registry()
                .generate_pgq_ddl_with_dialect(graph_name, dialect)
                .map_err(to_py_schema_err)
        }
    }

    /// Emits relational table DDL (`CREATE TABLE IF NOT EXISTS`) for registered models.
    #[pyo3(signature = (model_names=None, dialect="postgres"))]
    fn generate_table_ddl(
        &self,
        model_names: Option<Vec<String>>,
        dialect: &str,
    ) -> PyResult<Vec<String>> {
        if let Some(names) = model_names {
            let str_names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            self.registry()
                .generate_table_ddl_for(&str_names, dialect)
                .map_err(to_py_schema_err)
        } else {
            self.registry()
                .generate_table_ddl(dialect)
                .map_err(to_py_schema_err)
        }
    }

    /// Emits full SQL/PGQ schema DDL in run order (tables, constraints, indexes, property graph).
    #[pyo3(signature = (graph_name, model_names=None, dialect="postgres"))]
    fn generate_pgq_schema_ddl(
        &self,
        graph_name: &str,
        model_names: Option<Vec<String>>,
        dialect: &str,
    ) -> PyResult<Vec<String>> {
        if let Some(names) = model_names {
            let str_names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            self.registry()
                .generate_pgq_schema_ddl_for(graph_name, &str_names, dialect)
                .map_err(to_py_schema_err)
        } else {
            self.registry()
                .generate_pgq_schema_ddl(graph_name, dialect)
                .map_err(to_py_schema_err)
        }
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` DDL statement.
    #[pyo3(signature = (graph_name, dialect="postgres"))]
    fn generate_pgq_drop_ddl(&self, graph_name: &str, dialect: &str) -> PyResult<String> {
        self.registry()
            .generate_pgq_drop_ddl_with_dialect(graph_name, dialect)
            .map_err(to_py_schema_err)
    }

    /// Emits a Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` DDL statement.
    #[pyo3(signature = (model_names=None))]
    fn generate_cypher25_graph_type_ddl(
        &self,
        model_names: Option<Vec<String>>,
    ) -> PyResult<String> {
        if let Some(names) = model_names {
            let str_names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            self.registry()
                .generate_cypher25_graph_type_ddl_for(&str_names)
                .map_err(to_py_schema_err)
        } else {
            self.registry()
                .generate_cypher25_graph_type_ddl()
                .map_err(to_py_schema_err)
        }
    }

    /// Emits a Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET {}` statement to reset the graph type.
    fn generate_cypher25_drop_graph_type_ddl(&self) -> PyResult<String> {
        Ok(self.registry().generate_cypher25_drop_graph_type_ddl())
    }

    /// Generates multi-dialect CREATE INDEX DDL statements for registered models.
    #[pyo3(signature = (dialect="cypher", model_names=None, graph_name=None))]
    fn generate_index_ddl(
        &self,
        dialect: &str,
        model_names: Option<Vec<String>>,
        graph_name: Option<&str>,
    ) -> PyResult<Vec<String>> {
        let str_names: Option<Vec<&str>> = model_names
            .as_ref()
            .map(|v| v.iter().map(|s| s.as_str()).collect());
        self.registry()
            .generate_index_ddl_with_graph(dialect, str_names.as_deref(), graph_name)
            .map_err(to_py_schema_err)
    }

    /// Generates multi-dialect CREATE CONSTRAINT DDL statements for registered models.
    #[pyo3(signature = (dialect="cypher", model_names=None, include_type_constraints=false, graph_name=None))]
    fn generate_constraint_ddl(
        &self,
        dialect: &str,
        model_names: Option<Vec<String>>,
        include_type_constraints: bool,
        graph_name: Option<&str>,
    ) -> PyResult<Vec<String>> {
        let str_names: Option<Vec<&str>> = model_names
            .as_ref()
            .map(|v| v.iter().map(|s| s.as_str()).collect());
        self.registry()
            .generate_constraint_ddl_with_graph(
                dialect,
                str_names.as_deref(),
                include_type_constraints,
                graph_name,
            )
            .map_err(to_py_schema_err)
    }

    /// Generates multi-dialect DROP INDEX DDL statements for registered models.
    #[pyo3(signature = (dialect="cypher", model_names=None, graph_name=None))]
    fn generate_drop_index_ddl(
        &self,
        dialect: &str,
        model_names: Option<Vec<String>>,
        graph_name: Option<&str>,
    ) -> PyResult<Vec<String>> {
        let str_names: Option<Vec<&str>> = model_names
            .as_ref()
            .map(|v| v.iter().map(|s| s.as_str()).collect());
        self.registry()
            .generate_drop_index_ddl_with_graph(dialect, str_names.as_deref(), graph_name)
            .map_err(to_py_schema_err)
    }

    /// Generates multi-dialect DROP CONSTRAINT DDL statements for registered models.
    #[pyo3(signature = (dialect="cypher", model_names=None, include_type_constraints=false, graph_name=None))]
    fn generate_drop_constraint_ddl(
        &self,
        dialect: &str,
        model_names: Option<Vec<String>>,
        include_type_constraints: bool,
        graph_name: Option<&str>,
    ) -> PyResult<Vec<String>> {
        let str_names: Option<Vec<&str>> = model_names
            .as_ref()
            .map(|v| v.iter().map(|s| s.as_str()).collect());
        self.registry()
            .generate_drop_constraint_ddl_with_graph(
                dialect,
                str_names.as_deref(),
                include_type_constraints,
                graph_name,
            )
            .map_err(to_py_schema_err)
    }

    /// Validates a query string against this schema registry instance.
    ///
    /// Pass `dialect="cypher"` for undirected Cypher patterns such as `(a)--(b)`.
    #[pyo3(signature = (query, dialect=None))]
    fn validate_query<'py>(
        &self,
        query: &str,
        dialect: Option<&str>,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let topology = topology_from_query_and_optional_dialect(query, dialect)?;
        let report = self.registry().validate_topology(&topology);
        conformance_report_to_py_dict(&report, py)
    }

    fn __repr__(&self) -> String {
        format!(
            "NativeSchemaRegistry(nodes={}, relationships={})",
            self.registry().node_schemas().len(),
            self.registry().relationship_schemas().len()
        )
    }
}

/// Emits Cypher node DDL (labels, indexes and constraints) for one node schema.
#[pyfunction]
#[pyo3(signature = (node, include_type_constraints=false))]
fn emit_cypher_node_ddl(
    node: &Bound<'_, PyAny>,
    include_type_constraints: bool,
) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_cypher_node_ddl(&schema, include_type_constraints).map_err(to_py_schema_err)
}

/// Emits Cypher relationship DDL for one relationship schema.
#[pyfunction]
#[pyo3(signature = (rel, include_type_constraints=false))]
fn emit_cypher_rel_ddl(
    rel: &Bound<'_, PyAny>,
    include_type_constraints: bool,
) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_cypher_rel_ddl(&schema, include_type_constraints).map_err(to_py_schema_err)
}

/// Emits Cypher DROP statements for one node schema's indexes and constraints.
#[pyfunction]
#[pyo3(signature = (node, include_type_constraints=false))]
fn emit_cypher_drop_node_ddl(
    node: &Bound<'_, PyAny>,
    include_type_constraints: bool,
) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_cypher_drop_node_ddl(&schema, include_type_constraints)
        .map_err(to_py_schema_err)
}

/// Emits Cypher DROP statements for one relationship schema's indexes and constraints.
#[pyfunction]
#[pyo3(signature = (rel, include_type_constraints=false))]
fn emit_cypher_drop_rel_ddl(
    rel: &Bound<'_, PyAny>,
    include_type_constraints: bool,
) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_cypher_drop_rel_ddl(&schema, include_type_constraints)
        .map_err(to_py_schema_err)
}

/// Emits Memgraph node DDL for one node schema.
#[pyfunction]
fn emit_memgraph_node_ddl(node: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_memgraph_node_ddl(&schema).map_err(to_py_schema_err)
}

/// Emits Memgraph relationship DDL for one relationship schema.
#[pyfunction]
fn emit_memgraph_rel_ddl(rel: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_memgraph_rel_ddl(&schema).map_err(to_py_schema_err)
}

/// Emits Memgraph DROP statements for one node schema.
#[pyfunction]
fn emit_memgraph_drop_node_ddl(node: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_memgraph_drop_node_ddl(&schema).map_err(to_py_schema_err)
}

/// Emits Memgraph DROP statements for one relationship schema.
#[pyfunction]
fn emit_memgraph_drop_rel_ddl(rel: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_memgraph_drop_rel_ddl(&schema).map_err(to_py_schema_err)
}

/// Emits an ISO GQL ALTER GRAPH TYPE node-type DDL statement.
#[pyfunction]
fn emit_gql_alter_node_ddl(node: &Bound<'_, PyAny>) -> PyResult<String> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_gql_alter_node_ddl(&schema).map_err(to_py_schema_err)
}

/// Emits an ISO GQL ALTER GRAPH TYPE relationship-type DDL statement.
#[pyfunction]
#[pyo3(signature = (rel, source_label=None, target_label=None))]
fn emit_gql_alter_rel_ddl(
    rel: &Bound<'_, PyAny>,
    source_label: Option<&str>,
    target_label: Option<&str>,
) -> PyResult<String> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_gql_alter_rel_ddl(&schema, source_label, target_label)
        .map_err(to_py_schema_err)
}

/// Emits an ISO GQL CREATE GRAPH TYPE statement for the supplied schemas.
#[pyfunction]
#[pyo3(signature = (graph_type_name, nodes=None, rels=None))]
fn emit_gql_graph_type_ddl(
    graph_type_name: &str,
    nodes: Option<Vec<Bound<'_, PyAny>>>,
    rels: Option<Vec<Bound<'_, PyAny>>>,
) -> PyResult<String> {
    let mut node_schemas = Vec::new();
    if let Some(n_list) = nodes {
        for n in &n_list {
            node_schemas.push(extract_node_schema(n)?);
        }
    }
    let mut rel_schemas = Vec::new();
    if let Some(r_list) = rels {
        for r in &r_list {
            rel_schemas.push(extract_rel_schema(r)?);
        }
    }
    let node_refs: Vec<&NodeSchema> = node_schemas.iter().collect();
    let rel_refs: Vec<&RelationshipSchema> = rel_schemas.iter().collect();
    voyager_ogm::emit_gql_graph_type_ddl(graph_type_name, &node_refs, &rel_refs)
        .map_err(to_py_schema_err)
}

/// Emits an ISO GQL DROP GRAPH TYPE statement.
#[pyfunction]
fn emit_gql_drop_graph_type_ddl(graph_type_name: &str) -> PyResult<String> {
    voyager_ogm::emit_gql_drop_graph_type_ddl(graph_type_name).map_err(to_py_schema_err)
}

/// Emits a SQL:2023 PGQ or DuckPGQ CREATE PROPERTY GRAPH statement.
#[pyfunction]
#[pyo3(signature = (graph_name, nodes=None, rels=None, dialect="postgres"))]
fn emit_pgq_property_graph_ddl(
    graph_name: &str,
    nodes: Option<Vec<Bound<'_, PyAny>>>,
    rels: Option<Vec<Bound<'_, PyAny>>>,
    dialect: &str,
) -> PyResult<String> {
    let mut node_schemas = Vec::new();
    if let Some(n_list) = nodes {
        for n in &n_list {
            node_schemas.push(extract_node_schema(n)?);
        }
    }
    let mut rel_schemas = Vec::new();
    if let Some(r_list) = rels {
        for r in &r_list {
            rel_schemas.push(extract_rel_schema(r)?);
        }
    }
    let node_refs: Vec<&NodeSchema> = node_schemas.iter().collect();
    let rel_refs: Vec<&RelationshipSchema> = rel_schemas.iter().collect();
    voyager_ogm::emit_pgq_property_graph_ddl_with_dialect(
        graph_name, &node_refs, &rel_refs, dialect,
    )
    .map_err(to_py_schema_err)
}

/// Emits relational table DDL for the supplied node and relationship schemas.
#[pyfunction]
#[pyo3(signature = (nodes=None, rels=None, dialect="postgres"))]
fn emit_table_ddl(
    nodes: Option<Vec<Bound<'_, PyAny>>>,
    rels: Option<Vec<Bound<'_, PyAny>>>,
    dialect: &str,
) -> PyResult<Vec<String>> {
    let mut node_schemas = Vec::new();
    if let Some(n_list) = nodes {
        for n in &n_list {
            node_schemas.push(extract_node_schema(n)?);
        }
    }
    let mut rel_schemas = Vec::new();
    if let Some(r_list) = rels {
        for r in &r_list {
            rel_schemas.push(extract_rel_schema(r)?);
        }
    }
    let node_refs: Vec<&NodeSchema> = node_schemas.iter().collect();
    let rel_refs: Vec<&RelationshipSchema> = rel_schemas.iter().collect();
    voyager_ogm::emit_table_ddl(&node_refs, &rel_refs, dialect).map_err(to_py_schema_err)
}

/// Emits table and property-graph DDL together for the supplied schemas.
#[pyfunction]
#[pyo3(signature = (graph_name, nodes=None, rels=None, dialect="postgres"))]
fn emit_pgq_schema_ddl(
    graph_name: &str,
    nodes: Option<Vec<Bound<'_, PyAny>>>,
    rels: Option<Vec<Bound<'_, PyAny>>>,
    dialect: &str,
) -> PyResult<Vec<String>> {
    let mut node_schemas = Vec::new();
    if let Some(n_list) = nodes {
        for n in &n_list {
            node_schemas.push(extract_node_schema(n)?);
        }
    }
    let mut rel_schemas = Vec::new();
    if let Some(r_list) = rels {
        for r in &r_list {
            rel_schemas.push(extract_rel_schema(r)?);
        }
    }
    let node_refs: Vec<&NodeSchema> = node_schemas.iter().collect();
    let rel_refs: Vec<&RelationshipSchema> = rel_schemas.iter().collect();
    voyager_ogm::emit_pgq_schema_ddl(graph_name, &node_refs, &rel_refs, dialect)
        .map_err(to_py_schema_err)
}

/// Emits a SQL:2023 PGQ or DuckPGQ DROP PROPERTY GRAPH statement.
#[pyfunction]
#[pyo3(signature = (graph_name, dialect="postgres"))]
fn emit_pgq_drop_property_graph_ddl(graph_name: &str, dialect: &str) -> PyResult<String> {
    voyager_ogm::emit_pgq_drop_property_graph_ddl_with_dialect(graph_name, dialect)
        .map_err(to_py_schema_err)
}

/// Emits a Cypher 25 ALTER CURRENT GRAPH TYPE SET type-definition statement.
#[pyfunction]
#[pyo3(signature = (nodes=None, rels=None))]
fn emit_cypher25_graph_type_ddl(
    nodes: Option<Vec<Bound<'_, PyAny>>>,
    rels: Option<Vec<Bound<'_, PyAny>>>,
) -> PyResult<String> {
    let mut node_schemas = Vec::new();
    if let Some(n_list) = nodes {
        for n in &n_list {
            node_schemas.push(extract_node_schema(n)?);
        }
    }
    let mut rel_schemas = Vec::new();
    if let Some(r_list) = rels {
        for r in &r_list {
            rel_schemas.push(extract_rel_schema(r)?);
        }
    }
    let node_refs: Vec<&NodeSchema> = node_schemas.iter().collect();
    let rel_refs: Vec<&RelationshipSchema> = rel_schemas.iter().collect();
    voyager_ogm::emit_cypher25_graph_type_ddl(&node_refs, &rel_refs).map_err(to_py_schema_err)
}

/// Emits a Cypher 25 ALTER CURRENT GRAPH TYPE SET {} reset statement.
#[pyfunction]
fn emit_cypher25_drop_graph_type_ddl() -> PyResult<String> {
    Ok(voyager_ogm::emit_cypher25_drop_graph_type_ddl())
}

/// Emits CREATE INDEX DDL for one node schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (node, dialect="cypher", graph_name=None))]
fn emit_node_index_ddl(
    node: &Bound<'_, PyAny>,
    dialect: &str,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_node_index_ddl_with_graph(&schema, dialect, graph_name)
        .map_err(to_py_schema_err)
}

/// Emits CREATE INDEX DDL for one relationship schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (rel, dialect="cypher", graph_name=None))]
fn emit_rel_index_ddl(
    rel: &Bound<'_, PyAny>,
    dialect: &str,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_rel_index_ddl_with_graph(&schema, dialect, graph_name)
        .map_err(to_py_schema_err)
}

/// Emits CREATE CONSTRAINT DDL for one node schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (node, dialect="cypher", include_type_constraints=false, graph_name=None))]
fn emit_node_constraint_ddl(
    node: &Bound<'_, PyAny>,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_node_constraint_ddl_with_graph(
        &schema,
        dialect,
        include_type_constraints,
        graph_name,
    )
    .map_err(to_py_schema_err)
}

/// Emits CREATE CONSTRAINT DDL for one relationship schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (rel, dialect="cypher", include_type_constraints=false, graph_name=None))]
fn emit_rel_constraint_ddl(
    rel: &Bound<'_, PyAny>,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_rel_constraint_ddl_with_graph(
        &schema,
        dialect,
        include_type_constraints,
        graph_name,
    )
    .map_err(to_py_schema_err)
}

/// Emits DROP INDEX DDL for one node schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (node, dialect="cypher", graph_name=None))]
fn emit_node_drop_index_ddl(
    node: &Bound<'_, PyAny>,
    dialect: &str,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_node_drop_index_ddl_with_graph(&schema, dialect, graph_name)
        .map_err(to_py_schema_err)
}

/// Emits DROP INDEX DDL for one relationship schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (rel, dialect="cypher", graph_name=None))]
fn emit_rel_drop_index_ddl(
    rel: &Bound<'_, PyAny>,
    dialect: &str,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_rel_drop_index_ddl_with_graph(&schema, dialect, graph_name)
        .map_err(to_py_schema_err)
}

/// Emits DROP CONSTRAINT DDL for one node schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (node, dialect="cypher", include_type_constraints=false, graph_name=None))]
fn emit_node_drop_constraint_ddl(
    node: &Bound<'_, PyAny>,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_node_schema(node)?;
    voyager_ogm::emit_node_drop_constraint_ddl_with_graph(
        &schema,
        dialect,
        include_type_constraints,
        graph_name,
    )
    .map_err(to_py_schema_err)
}

/// Emits DROP CONSTRAINT DDL for one relationship schema in the selected dialect.
#[pyfunction]
#[pyo3(signature = (rel, dialect="cypher", include_type_constraints=false, graph_name=None))]
fn emit_rel_drop_constraint_ddl(
    rel: &Bound<'_, PyAny>,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> PyResult<Vec<String>> {
    let schema = extract_rel_schema(rel)?;
    voyager_ogm::emit_rel_drop_constraint_ddl_with_graph(
        &schema,
        dialect,
        include_type_constraints,
        graph_name,
    )
    .map_err(to_py_schema_err)
}

/// Returns the canonical deterministic vector index name for a given label and property across dialects.
///
/// Note: Defaults to Cypher naming (`index_{label.to_lowercase()}_{prop.to_lowercase()}`)
/// if `dialect` is omitted or unrecognized.
#[pyfunction]
#[pyo3(signature = (label, prop, dialect=None))]
fn canonical_vector_index_name(label: &str, prop: &str, dialect: Option<&str>) -> PyResult<String> {
    let ddl_dialect = if let Some(d) = dialect {
        DdlDialect::parse_str(d).unwrap_or(DdlDialect::Cypher)
    } else {
        DdlDialect::Cypher
    };
    Ok(core_canonical_vector_index_name(label, prop, ddl_dialect))
}

/// Returns the canonical deterministic full-text index name for a given label and properties across dialects.
///
/// Note: Defaults to Cypher naming (`index_{label.to_lowercase()}_{props.join("_").to_lowercase()}`)
/// if `dialect` is omitted or unrecognized.
#[pyfunction]
#[pyo3(signature = (label, properties, dialect=None))]
fn canonical_fulltext_index_name(
    label: &str,
    properties: Vec<String>,
    dialect: Option<&str>,
) -> PyResult<String> {
    let ddl_dialect = if let Some(d) = dialect {
        DdlDialect::parse_str(d).unwrap_or(DdlDialect::Cypher)
    } else {
        DdlDialect::Cypher
    };
    Ok(core_canonical_fulltext_index_name(
        label,
        &properties,
        ddl_dialect,
    ))
}

/// Adapts a Memgraph MAGE Tantivy query using quote-aware lexical scanning.
#[pyfunction]
#[pyo3(signature = (query, properties=vec![]))]
fn adapt_tantivy_query(query: &str, properties: Vec<String>) -> PyResult<String> {
    Ok(core_adapt_tantivy_query(query, &properties))
}

/// Resolves cross-dialect full-text procedure name, target arguments, and query adaptation.
#[allow(clippy::too_many_arguments)]
#[pyfunction]
#[pyo3(signature = (dialect, is_relationship, target_name, falkordb_target, query_string, properties=vec![]))]
fn resolve_fulltext_search<'py>(
    py: Python<'py>,
    dialect: &str,
    is_relationship: bool,
    target_name: &str,
    falkordb_target: &str,
    query_string: &str,
    properties: Vec<String>,
) -> PyResult<Bound<'py, PyDict>> {
    let d = DdlDialect::parse_str(dialect).unwrap_or(DdlDialect::Cypher);
    let resolved = core_resolve_fulltext_search(
        d,
        is_relationship,
        target_name,
        falkordb_target,
        query_string,
        &properties,
    );
    let dict = PyDict::new(py);
    dict.set_item("procedure", resolved.procedure)?;
    dict.set_item("target_argument", resolved.target_argument)?;
    dict.set_item("query_string", resolved.query_string)?;
    dict.set_item("yield_entity", resolved.yield_entity)?;
    Ok(dict)
}

/// Connects to `uri` and returns its live graph schema as a JSON string.
///
/// The JSON is the `voyager_drivers::introspect` result, identical to
/// `voyager introspect --format json`. The GIL is released while the catalog
/// queries run. Connection and query failures raise `VoyagerError` with the
/// driver error code; Apache AGE and DuckDB raise `VoyagerError` with code
/// `UNSUPPORTED_FEATURE`.
#[pyfunction]
#[pyo3(signature = (uri, sample_size=voyager_drivers::introspect::DEFAULT_SAMPLE_SIZE, database=None, graph_name=None, dialect=None))]
fn introspect_schema_json(
    py: Python<'_>,
    uri: &str,
    sample_size: usize,
    database: Option<String>,
    graph_name: Option<String>,
    dialect: Option<String>,
) -> PyResult<String> {
    let mut parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    if let Some(db) = database.filter(|value| !value.is_empty()) {
        parsed.database = Some(db);
    }
    if let Some(graph) = graph_name.filter(|value| !value.is_empty()) {
        if parsed.protocol == voyager_drivers::uri::DatabaseProtocol::Redis {
            parsed.database = Some(graph.clone());
        }
        parsed.params.insert("graph".to_string(), graph);
    }
    if parsed.protocol == voyager_drivers::uri::DatabaseProtocol::Postgres
        && voyager_drivers::uri::dialect_requests_age(dialect.as_deref())
    {
        parsed
            .params
            .insert("dialect".to_string(), "age".to_string());
    }
    let options = voyager_drivers::IntrospectOptions::new().with_sample_size(sample_size);
    let schema = py
        .detach(|| {
            get_tokio_runtime()
                .block_on(async move { voyager_drivers::introspect(&parsed, &options).await })
        })
        .map_err(|error| {
            let msg = voyager_drivers::introspect::describe_error(&error);
            errors::net_err_to_py_with_message(&error, msg)
        })?;
    serde_json::to_string(&schema.to_json_value())
        .map_err(|error| PyRuntimeError::new_err(format!("JSON serialization failed: {error}")))
}

/// Computes a capability-aware [`SchemaDiff`] between declared and observed
/// Schema Spec v1 JSON documents and returns the diff as JSON.
#[pyfunction]
#[pyo3(signature = (declared_json, observed_json, engine, edition=None))]
fn diff_schemas_json(
    declared_json: &str,
    observed_json: &str,
    engine: &str,
    edition: Option<&str>,
) -> PyResult<String> {
    let declared = SchemaDocument::from_json_str(declared_json).map_err(errors::core_err_to_py)?;
    let observed = SchemaDocument::from_json_str(observed_json).map_err(errors::core_err_to_py)?;
    let target = EngineTarget::parse(engine, edition).map_err(errors::core_err_to_py)?;
    let diff = SchemaDiff::diff(&declared, &observed, target);
    diff.to_json_string().map_err(errors::core_err_to_py)
}

fn parse_migration_direction_py(
    direction: &str,
) -> PyResult<voyager_ogm::migrations::MigrationDirection> {
    match direction.trim().to_ascii_lowercase().as_str() {
        "upgrade" | "up" => Ok(voyager_ogm::migrations::MigrationDirection::Upgrade),
        "downgrade" | "down" => Ok(voyager_ogm::migrations::MigrationDirection::Downgrade),
        _ => Err(errors::core_err_to_py(voyager_ogm::Error::MigrationError(
            format!("Invalid migration direction '{direction}'; expected 'upgrade' or 'downgrade'"),
        ))),
    }
}

fn migration_net_err_to_py(error: voyager_drivers::NetError) -> PyErr {
    let msg = voyager_drivers::migrations::describe_error(&error);
    errors::net_err_to_py_with_message(&error, msg)
}

fn serialize_migration_json(value: serde_json::Result<String>) -> PyResult<String> {
    value.map_err(|error| PyRuntimeError::new_err(format!("JSON serialization failed: {error}")))
}

fn parse_options_json(
    options_json: Option<&str>,
) -> PyResult<serde_json::Map<String, serde_json::Value>> {
    match options_json {
        None | Some("") => Ok(serde_json::Map::new()),
        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(serde_json::Value::Object(map)) => Ok(map),
            Ok(_) => Err(errors::make_input_value_err(
                "Migration options_json must be a JSON object",
            )),
            Err(err) => Err(errors::make_input_value_err(format!(
                "Invalid migration options_json: {err}"
            ))),
        },
    }
}

fn opt_str(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    map.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn opt_bool(map: &serde_json::Map<String, serde_json::Value>, key: &str, default: bool) -> bool {
    map.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn opt_u64(map: &serde_json::Map<String, serde_json::Value>, key: &str, default: u64) -> u64 {
    map.get(key).and_then(|v| v.as_u64()).unwrap_or(default)
}

fn opt_str_list(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> PyResult<Vec<String>> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str().map(str::to_string).ok_or_else(|| {
                    errors::make_input_value_err(format!("{key} entries must be strings"))
                })
            })
            .collect(),
        _ => Err(errors::make_input_value_err(format!(
            "{key} must be an array of strings"
        ))),
    }
}

fn parse_run_options(
    migrations_dir: &str,
    map: &serde_json::Map<String, serde_json::Value>,
) -> PyResult<(
    voyager_ogm::migrations::MigrationDirection,
    voyager_drivers::migrations::MigrationRunOptions,
)> {
    let dir_str = opt_str(map, "direction").unwrap_or_else(|| "upgrade".to_string());
    let direction = parse_migration_direction_py(&dir_str)?;
    let allow_destructive_steps = opt_str_list(map, "allow_destructive_steps")?;
    let opts = voyager_drivers::migrations::MigrationRunOptions::new()
        .with_migrations_dir(migrations_dir)
        .with_sum_file(opt_str(map, "sum_file").map(std::path::PathBuf::from))
        .with_to(opt_str(map, "to"))
        .with_dry_run(opt_bool(map, "dry_run", false))
        .with_plan_hash(opt_str(map, "plan_hash"))
        .with_resume(opt_bool(map, "resume", false))
        .with_read_only(opt_bool(map, "read_only", false))
        .with_protected(opt_bool(map, "protected", false))
        .with_allow_destructive(opt_bool(map, "allow_destructive", false))
        .with_allow_destructive_steps(allow_destructive_steps)
        .with_allow_unsupported(opt_bool(map, "allow_unsupported", false))
        .with_graph_name(opt_str(map, "graph_name"))
        .with_database(opt_str(map, "database"))
        .with_dialect(opt_str(map, "dialect"))
        .with_lock_ttl_seconds(opt_u64(
            map,
            "lock_ttl_seconds",
            voyager_drivers::migrations::DEFAULT_LOCK_TTL_SECONDS,
        ))
        .with_owner_id(opt_str(map, "owner_id"));
    Ok((direction, opts))
}

/// Inspects applied, pending, checksum, lock, and optional live schema drift status as JSON.
#[pyfunction]
#[pyo3(signature = (uri, migrations_dir, declared_schema_json=None, options_json=None))]
fn migrate_status_json(
    py: Python<'_>,
    uri: &str,
    migrations_dir: &str,
    declared_schema_json: Option<&str>,
    options_json: Option<&str>,
) -> PyResult<String> {
    let parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    let declared = match declared_schema_json {
        Some(raw) => Some(SchemaDocument::from_json_str(raw).map_err(errors::core_err_to_py)?),
        None => None,
    };
    let map = parse_options_json(options_json)?;
    let drift_opts = voyager_drivers::migrations::DriftOptions::new()
        .with_sample_size(opt_u64(
            &map,
            "sample_size",
            voyager_drivers::introspect::DEFAULT_SAMPLE_SIZE as u64,
        ) as usize)
        .with_label_prefix(opt_str(&map, "label_prefix"))
        .with_graph_name(opt_str(&map, "graph_name"))
        .with_database(opt_str(&map, "database"))
        .with_dialect(opt_str(&map, "dialect"))
        .with_sum_file(opt_str(&map, "sum_file").map(std::path::PathBuf::from));
    let dir = std::path::PathBuf::from(migrations_dir);
    let st = mig_tracing::with_migration_bridge(py, || {
        py.detach(|| {
            get_tokio_runtime().block_on(async move {
                voyager_drivers::migrations::status(
                    &parsed,
                    &dir,
                    declared.as_ref(),
                    Some(&drift_opts),
                )
                .await
            })
        })
    })
    .map_err(migration_net_err_to_py)?;
    serialize_migration_json(serde_json::to_string(&st))
}

/// Computes an exact live database migration plan without acquiring locks or mutating the DB.
#[pyfunction]
#[pyo3(signature = (uri, migrations_dir, options_json=None))]
fn migrate_plan_json(
    py: Python<'_>,
    uri: &str,
    migrations_dir: &str,
    options_json: Option<&str>,
) -> PyResult<String> {
    let parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    let map = parse_options_json(options_json)?;
    let (direction, mut opts) = parse_run_options(migrations_dir, &map)?;
    opts.dry_run = true;
    let plan = mig_tracing::with_migration_bridge(py, || {
        py.detach(|| {
            get_tokio_runtime().block_on(async move {
                voyager_drivers::migrations::plan(&parsed, direction, &opts).await
            })
        })
    })
    .map_err(migration_net_err_to_py)?;
    serialize_migration_json(serde_json::to_string(&plan))
}

/// Computes an offline migration plan for `engine` without connecting to a database.
#[pyfunction]
#[pyo3(signature = (migrations_dir, engine, options_json=None))]
fn migrate_plan_offline_json(
    py: Python<'_>,
    migrations_dir: &str,
    engine: &str,
    options_json: Option<&str>,
) -> PyResult<String> {
    let map = parse_options_json(options_json)?;
    let (direction, opts) = parse_run_options(migrations_dir, &map)?;
    let edition = opt_str(&map, "edition");
    let from_revision = opt_str(&map, "from_revision");
    let target = EngineTarget::parse(engine, edition.as_deref()).map_err(errors::core_err_to_py)?;
    let dir = std::path::Path::new(migrations_dir);
    let chain =
        voyager_ogm::migrations::load_migrations_dir(dir).map_err(errors::core_err_to_py)?;
    let sum_path = voyager_ogm::migrations::resolve_sum_path(dir, opts.sum_file.as_deref());
    let _ = voyager_ogm::migrations::verify_voyager_sum_at_if_present(&sum_path, &chain)
        .map_err(errors::core_err_to_py)?;
    let compile_opts = voyager_ogm::migrations::CompileMigrationOptions::new()
        .with_graph_name(opts.graph_name)
        .with_database(opts.database)
        .with_allow_unsupported(opts.allow_unsupported)
        .with_protected(opts.protected)
        .with_allow_destructive(opts.allow_destructive)
        .with_expected_plan_hash(opt_str(&map, "plan_hash"));
    let plan = mig_tracing::with_migration_bridge(py, || {
        voyager_ogm::migrations::compile_plan(
            &chain,
            direction,
            from_revision.as_deref(),
            opts.to.as_deref(),
            target,
            &compile_opts,
        )
    })
    .map_err(errors::core_err_to_py)?;
    voyager_ogm::migrations::check_plan_guardrails(&plan, &compile_opts)
        .map_err(errors::core_err_to_py)?;
    serialize_migration_json(serde_json::to_string(&plan))
}

/// Applies (`upgrade`) or rolls back (`downgrade`) migrations against a live database.
#[pyfunction]
#[pyo3(signature = (uri, migrations_dir, options_json=None))]
fn migrate_apply_json(
    py: Python<'_>,
    uri: &str,
    migrations_dir: &str,
    options_json: Option<&str>,
) -> PyResult<String> {
    let parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    let map = parse_options_json(options_json)?;
    let (direction, opts) = parse_run_options(migrations_dir, &map)?;
    let result = mig_tracing::with_migration_bridge(py, || {
        py.detach(|| {
            get_tokio_runtime().block_on(async move {
                match direction {
                    voyager_ogm::migrations::MigrationDirection::Upgrade => {
                        voyager_drivers::migrations::upgrade(&parsed, &opts).await
                    }
                    voyager_ogm::migrations::MigrationDirection::Downgrade => {
                        voyager_drivers::migrations::downgrade(&parsed, &opts).await
                    }
                }
            })
        })
    })
    .map_err(migration_net_err_to_py)?;
    serialize_migration_json(serde_json::to_string(&result))
}

/// Validates migration graph structure, step safety/down-reversibility, and compilation offline.
#[pyfunction]
#[pyo3(signature = (migrations_dir, engine=None, edition=None, sum_file=None))]
fn migrate_lint_json(
    py: Python<'_>,
    migrations_dir: &str,
    engine: Option<&str>,
    edition: Option<&str>,
    sum_file: Option<&str>,
) -> PyResult<String> {
    let target = match engine {
        Some(eng) => Some(EngineTarget::parse(eng, edition).map_err(errors::core_err_to_py)?),
        None => None,
    };
    let report = mig_tracing::with_migration_bridge(py, || {
        voyager_ogm::migrations::lint_migrations_with_sum(
            std::path::Path::new(migrations_dir),
            sum_file.map(std::path::Path::new),
            target,
        )
    })
    .map_err(errors::core_err_to_py)?;
    serialize_migration_json(serde_json::to_string(&report))
}

/// Validates `voyager.sum` checksums (or writes `voyager.sum` when `write_sum=True`) and optional DB checksums.
#[pyfunction]
#[pyo3(signature = (migrations_dir, uri=None, write_sum=false, graph_name=None, sum_file=None, options_json=None))]
fn migrate_validate_json(
    py: Python<'_>,
    migrations_dir: &str,
    uri: Option<&str>,
    write_sum: bool,
    graph_name: Option<String>,
    sum_file: Option<&str>,
    options_json: Option<&str>,
) -> PyResult<String> {
    let map = parse_options_json(options_json)?;
    let allow_missing_sum = opt_bool(&map, "allow_missing_sum", false);
    let database = opt_str(&map, "database");
    let dialect = opt_str(&map, "dialect");
    let dir = std::path::Path::new(migrations_dir);
    let sum_path =
        voyager_ogm::migrations::resolve_sum_path(dir, sum_file.map(std::path::Path::new));
    let chain =
        voyager_ogm::migrations::load_migrations_dir(dir).map_err(errors::core_err_to_py)?;
    if write_sum {
        voyager_ogm::migrations::write_voyager_sum_at(&sum_path, &chain)
            .map_err(errors::core_err_to_py)?;
    }
    let manifest_present =
        voyager_ogm::migrations::verify_voyager_sum_at_if_present(&sum_path, &chain)
            .map_err(errors::core_err_to_py)?;
    let mut errors = Vec::new();
    if !manifest_present && !allow_missing_sum {
        errors.push(format!(
            "Missing checksum manifest '{}'; pass write_sum=True to create it or allow_missing_sum=True to bypass",
            sum_path.display()
        ));
    }
    if let Some(raw_uri) = uri {
        let parsed = voyager_drivers::ParsedUri::parse(raw_uri).map_err(errors::net_err_to_py)?;
        let dir_owned = dir.to_path_buf();
        let drift_opts = voyager_drivers::migrations::DriftOptions::new()
            .with_graph_name(graph_name)
            .with_database(database)
            .with_dialect(dialect)
            .with_sum_file(sum_file.map(std::path::PathBuf::from));
        let st = mig_tracing::with_migration_bridge(py, || {
            py.detach(|| {
                get_tokio_runtime().block_on(async move {
                    voyager_drivers::migrations::status(
                        &parsed,
                        &dir_owned,
                        None,
                        Some(&drift_opts),
                    )
                    .await
                })
            })
        })
        .map_err(migration_net_err_to_py)?;
        errors.extend(st.checksum_errors);
    }
    let valid = errors.is_empty();
    let revisions: Vec<&str> = chain
        .revisions
        .iter()
        .map(|r| r.revision.id.as_str())
        .collect();
    let head = chain.head().map(|r| r.revision.id.as_str());
    let payload = serde_json::json!({
        "valid": valid,
        "revisions": revisions,
        "head": head,
        "checksum_manifest_present": manifest_present,
        "wrote_sum": write_sum,
        "errors": errors,
    });
    serialize_migration_json(serde_json::to_string(&payload))
}

/// Computes a live schema drift report comparing `declared_schema_json` against the DB at `uri`.
#[pyfunction]
#[pyo3(signature = (
    uri,
    declared_schema_json,
    sample_size=voyager_drivers::introspect::DEFAULT_SAMPLE_SIZE,
    label_prefix=None,
    graph_name=None,
    options_json=None,
))]
fn migrate_drift_json(
    py: Python<'_>,
    uri: &str,
    declared_schema_json: &str,
    sample_size: usize,
    label_prefix: Option<String>,
    graph_name: Option<String>,
    options_json: Option<&str>,
) -> PyResult<String> {
    let map = parse_options_json(options_json)?;
    let parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    let declared =
        SchemaDocument::from_json_str(declared_schema_json).map_err(errors::core_err_to_py)?;
    let opts = voyager_drivers::migrations::DriftOptions::new()
        .with_sample_size(sample_size)
        .with_label_prefix(label_prefix)
        .with_graph_name(graph_name)
        .with_database(opt_str(&map, "database"))
        .with_dialect(opt_str(&map, "dialect"));
    let report = mig_tracing::with_migration_bridge(py, || {
        py.detach(|| {
            get_tokio_runtime().block_on(async move {
                voyager_drivers::migrations::drift_report(&parsed, &declared, &opts).await
            })
        })
    })
    .map_err(migration_net_err_to_py)?;
    serialize_migration_json(serde_json::to_string(&report))
}

/// Acquires the migration lease lock on `uri` for `owner` with `ttl_seconds`.
#[pyfunction]
#[pyo3(signature = (uri, owner, ttl_seconds=voyager_drivers::migrations::DEFAULT_LOCK_TTL_SECONDS, graph_name=None))]
fn migrate_acquire_lock(
    py: Python<'_>,
    uri: &str,
    owner: &str,
    ttl_seconds: u64,
    graph_name: Option<String>,
) -> PyResult<()> {
    let parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    let owner_owned = owner.to_string();
    py.detach(|| {
        get_tokio_runtime().block_on(async move {
            voyager_drivers::migrations::acquire_migration_lock(
                &parsed,
                graph_name.as_deref(),
                &owner_owned,
                ttl_seconds,
            )
            .await
        })
    })
    .map_err(migration_net_err_to_py)
}

/// Releases the migration lease lock on `uri` held by `owner`.
#[pyfunction]
#[pyo3(signature = (uri, owner, graph_name=None))]
fn migrate_release_lock(
    py: Python<'_>,
    uri: &str,
    owner: &str,
    graph_name: Option<String>,
) -> PyResult<()> {
    let parsed = voyager_drivers::ParsedUri::parse(uri).map_err(errors::net_err_to_py)?;
    let owner_owned = owner.to_string();
    py.detach(|| {
        get_tokio_runtime().block_on(async move {
            voyager_drivers::migrations::release_migration_lock(
                &parsed,
                graph_name.as_deref(),
                &owner_owned,
            )
            .await
        })
    })
    .map_err(migration_net_err_to_py)
}

/// Discovers and resolves project configuration across all layers as JSON (secrets redacted by default).
#[pyfunction]
#[pyo3(signature = (start_dir=None, profile=None, env_file=None, redact=true))]
fn load_project_config_json(
    start_dir: Option<&str>,
    profile: Option<String>,
    env_file: Option<&str>,
    redact: bool,
) -> PyResult<String> {
    let resolved = voyager_ogm::config::load_project_config(
        &voyager_ogm::config::ConfigLoadOptions::new()
            .with_start_dir(start_dir.map(std::path::PathBuf::from))
            .with_profile(profile)
            .with_env_file(env_file.map(std::path::PathBuf::from)),
    )
    .map_err(errors::core_err_to_py)?;
    let output = if redact {
        resolved.redacted(voyager_drivers::redact::redact_uri)
    } else {
        resolved
    };
    serialize_migration_json(serde_json::to_string(&output))
}

/// Resolves project configuration and builds the credential-injected connection URI for opt-in SDK helpers.
#[pyfunction]
#[pyo3(signature = (start_dir=None, profile=None, env_file=None, resolve_credentials=true))]
fn resolve_project_connection_json(
    start_dir: Option<&str>,
    profile: Option<String>,
    env_file: Option<&str>,
    resolve_credentials: bool,
) -> PyResult<String> {
    let resolved = voyager_ogm::config::load_project_config(
        &voyager_ogm::config::ConfigLoadOptions::new()
            .with_start_dir(start_dir.map(std::path::PathBuf::from))
            .with_profile(profile)
            .with_env_file(env_file.map(std::path::PathBuf::from)),
    )
    .map_err(errors::core_err_to_py)?;
    let connection_uri = if resolve_credentials {
        match resolved.effective.uri.as_deref() {
            Some(raw_uri) => {
                let password = resolved
                    .resolve_effective_password(None)
                    .map_err(errors::core_err_to_py)?;
                Some(
                    voyager_drivers::inject_uri_credentials(
                        raw_uri,
                        resolved.effective.username.as_deref(),
                        password.as_deref(),
                    )
                    .map_err(errors::net_err_to_py)?,
                )
            }
            None => None,
        }
    } else {
        resolved.effective.uri.clone()
    };
    let redacted = resolved.redacted(voyager_drivers::redact::redact_uri);
    let payload = serde_json::json!({
        "connection_uri": connection_uri,
        "project_root": redacted.project_root,
        "sources": redacted.sources,
        "active_profile": redacted.active_profile,
        "effective": redacted.effective,
        "project": redacted.project,
        "migrations": redacted.migrations,
        "defaults": redacted.defaults,
        "ui": redacted.ui,
        "codegen": redacted.codegen,
        "warnings": redacted.warnings,
    });
    serialize_migration_json(serde_json::to_string(&payload))
}

/// Explicitly enables the Rust migration tracing -> Python `voyager_ogm.migrations` logger bridge.
#[pyfunction]
fn enable_migration_logging() -> bool {
    mig_tracing::enable_explicit();
    true
}

/// Bridges `voyager_ogm::migrations` and `voyager_drivers::migrations` tracing events into
/// Python's `logging.getLogger("voyager_ogm.migrations")` using a scoped dispatcher.
mod mig_tracing {
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use pyo3::prelude::*;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    static EXPLICIT_BRIDGE_ENABLED: AtomicBool = AtomicBool::new(false);

    pub(crate) fn enable_explicit() {
        EXPLICIT_BRIDGE_ENABLED.store(true, Ordering::SeqCst);
    }

    fn tracing_level_to_py(level: &Level) -> i32 {
        match *level {
            Level::ERROR => 40,
            Level::WARN => 30,
            Level::INFO => 20,
            Level::DEBUG => 10,
            Level::TRACE => 5,
        }
    }

    fn logger_effective_min_py_level(py: Python<'_>) -> Option<i32> {
        let logging = py.import("logging").ok()?;
        let null_handler = logging.getattr("NullHandler").ok()?;
        let mut logger = logging
            .call_method1("getLogger", ("voyager_ogm.migrations",))
            .ok()?;
        let mut has_real_handler = EXPLICIT_BRIDGE_ENABLED.load(Ordering::SeqCst);
        if !has_real_handler {
            loop {
                if let Ok(handlers) = logger.getattr("handlers")
                    && let Ok(iter) = handlers.try_iter()
                {
                    for h_res in iter {
                        if let Ok(h) = h_res
                            && !h.is_instance(&null_handler).unwrap_or(false)
                        {
                            has_real_handler = true;
                            break;
                        }
                    }
                }
                if has_real_handler {
                    break;
                }
                let propagate = logger
                    .getattr("propagate")
                    .and_then(|v| v.is_truthy())
                    .unwrap_or(false);
                if !propagate {
                    break;
                }
                let Ok(parent) = logger.getattr("parent") else {
                    break;
                };
                if parent.is_none() {
                    break;
                }
                logger = parent;
            }
        }
        if !has_real_handler {
            return None;
        }
        let target_logger = logging
            .call_method1("getLogger", ("voyager_ogm.migrations",))
            .ok()?;
        let level: i32 = target_logger
            .call_method0("getEffectiveLevel")
            .ok()?
            .extract()
            .ok()?;
        Some(level)
    }

    pub(crate) fn with_migration_bridge<T>(py: Python<'_>, f: impl FnOnce() -> T) -> T {
        let Some(min_py_level) = logger_effective_min_py_level(py) else {
            return f();
        };
        let dispatch = tracing::Dispatch::new(PyMigrationTracingSubscriber::new(min_py_level));
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        })
    }

    #[derive(Default)]
    struct Collector {
        message: Option<String>,
        fields: Vec<(String, String)>,
    }

    impl Visit for Collector {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "message" {
                self.message = Some(value.to_string());
            } else {
                self.fields
                    .push((field.name().to_string(), format!("{value:?}")));
            }
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.message = Some(format!("{value:?}"));
            } else {
                self.fields
                    .push((field.name().to_string(), format!("{value:?}")));
            }
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }

    type SpanRecord = (&'static str, Vec<(String, String)>);

    pub struct PyMigrationTracingSubscriber {
        min_py_level: i32,
        next_id: AtomicU64,
        spans: Mutex<HashMap<u64, SpanRecord>>,
        stack: Mutex<Vec<u64>>,
    }

    impl PyMigrationTracingSubscriber {
        pub fn new(min_py_level: i32) -> Self {
            Self {
                min_py_level,
                next_id: AtomicU64::new(1),
                spans: Mutex::new(HashMap::new()),
                stack: Mutex::new(Vec::new()),
            }
        }

        fn is_migration_target(target: &str) -> bool {
            target.starts_with("voyager_ogm::migrations")
                || target.starts_with("voyager_drivers::migrations")
        }

        fn snapshot_span_prefix(&self) -> String {
            let stack = self
                .stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let spans = self
                .spans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut parts = Vec::new();
            for id in stack {
                if let Some((name, fields)) = spans.get(&id) {
                    if fields.is_empty() {
                        parts.push((*name).to_string());
                    } else {
                        let kvs: Vec<String> =
                            fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
                        parts.push(format!("{name}{{{}}}", kvs.join(" ")));
                    }
                }
            }
            parts.join(":")
        }
    }

    impl Subscriber for PyMigrationTracingSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            Self::is_migration_target(metadata.target())
                && tracing_level_to_py(metadata.level()) >= self.min_py_level
        }

        fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
            Some(match self.min_py_level {
                l if l > 40 => tracing::metadata::LevelFilter::OFF,
                l if l > 30 => tracing::metadata::LevelFilter::ERROR,
                l if l > 20 => tracing::metadata::LevelFilter::WARN,
                l if l > 10 => tracing::metadata::LevelFilter::INFO,
                l if l > 5 => tracing::metadata::LevelFilter::DEBUG,
                _ => tracing::metadata::LevelFilter::TRACE,
            })
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mut collector = Collector::default();
            attrs.record(&mut collector);
            if let Ok(mut spans) = self.spans.lock() {
                spans.insert(raw, (attrs.metadata().name(), collector.fields));
            }
            Id::from_u64(raw)
        }

        fn record(&self, span: &Id, values: &Record<'_>) {
            let mut collector = Collector::default();
            values.record(&mut collector);
            if let Ok(mut spans) = self.spans.lock()
                && let Some(entry) = spans.get_mut(&span.into_u64())
            {
                entry.1.extend(collector.fields);
            }
        }

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let meta = event.metadata();
            if !self.enabled(meta) {
                return;
            }
            let py_level = tracing_level_to_py(meta.level());
            let mut collector = Collector::default();
            event.record(&mut collector);
            let span_ctx = self.snapshot_span_prefix();
            // All Mutex locks are released before acquiring the Python GIL.
            let mut formatted = String::new();
            if !span_ctx.is_empty() {
                let _ = write!(formatted, "[{span_ctx}] ");
            }
            if let Some(ref msg) = collector.message {
                formatted.push_str(msg);
            }
            for (idx, (k, v)) in collector.fields.iter().enumerate() {
                if idx > 0 || collector.message.is_some() {
                    formatted.push(' ');
                }
                let _ = write!(formatted, "{k}={v}");
            }
            Python::attach(|py| {
                let Ok(logging) = py.import("logging") else {
                    return;
                };
                let Ok(logger) = logging.call_method1("getLogger", ("voyager_ogm.migrations",))
                else {
                    return;
                };
                if let Ok(enabled_obj) = logger.call_method1("isEnabledFor", (py_level,))
                    && enabled_obj.is_truthy().unwrap_or(false)
                {
                    let _ = logger.call_method1("log", (py_level, formatted));
                }
            });
        }

        fn enter(&self, span: &Id) {
            if let Ok(mut stack) = self.stack.lock() {
                stack.push(span.into_u64());
            }
        }

        fn exit(&self, span: &Id) {
            let id = span.into_u64();
            if let Ok(mut stack) = self.stack.lock()
                && let Some(pos) = stack.iter().rposition(|x| *x == id)
            {
                stack.remove(pos);
            }
        }

        fn try_close(&self, id: Id) -> bool {
            if let Ok(mut spans) = self.spans.lock() {
                spans.remove(&id.into_u64());
            }
            true
        }
    }
}

/// Native Python module definition for `_voyager_rs`.
#[pymodule]
fn _voyager_rs(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(version, m)?)?;
    m.add_function(wrap_pyfunction!(format_timedelta_iso, m)?)?;
    m.add_function(wrap_pyfunction!(pgq_unavailable_guidance, m)?)?;
    m.add_function(wrap_pyfunction!(enable_migration_logging, m)?)?;
    m.add_function(wrap_pyfunction!(generate_synthetic_stream, m)?)?;
    m.add_function(wrap_pyfunction!(compile_query_from_spec, m)?)?;
    m.add_function(wrap_pyfunction!(dialect_is_cypher_family, m)?)?;
    m.add_function(wrap_pyfunction!(dialect_is_falkordb, m)?)?;
    m.add_function(wrap_pyfunction!(extract_topology_from_query, m)?)?;
    m.add_function(wrap_pyfunction!(
        governance::classify_statement_mutations,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(governance::classify_statement_verdict, m)?)?;
    m.add_function(wrap_pyfunction!(governance::enforce_statement_policy, m)?)?;
    m.add_function(wrap_pyfunction!(governance::enforce_compiled_policy, m)?)?;
    m.add_function(wrap_pyfunction!(validate_query_against_schema, m)?)?;
    m.add_function(wrap_pyfunction!(compile_bulk_create, m)?)?;
    m.add_function(wrap_pyfunction!(compile_bulk_merge, m)?)?;
    m.add_function(wrap_pyfunction!(compile_bulk_merge_create_only, m)?)?;
    m.add_function(wrap_pyfunction!(compile_bulk_merge_labels, m)?)?;
    m.add_function(wrap_pyfunction!(compile_bulk_create_rel, m)?)?;
    m.add_function(wrap_pyfunction!(get_query_cache_stats, m)?)?;
    m.add_function(wrap_pyfunction!(clear_query_cache, m)?)?;
    m.add_function(wrap_pyfunction!(get_runtime_pid, m)?)?;
    m.add_function(wrap_pyfunction!(emit_cypher_node_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_cypher_rel_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_cypher_drop_node_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_cypher_drop_rel_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_memgraph_node_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_memgraph_rel_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_memgraph_drop_node_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_memgraph_drop_rel_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_gql_alter_node_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_gql_alter_rel_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_gql_graph_type_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_gql_drop_graph_type_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_pgq_property_graph_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_pgq_drop_property_graph_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_table_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_pgq_schema_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_cypher25_graph_type_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_cypher25_drop_graph_type_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_node_index_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_rel_index_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_node_constraint_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_rel_constraint_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_node_drop_index_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_rel_drop_index_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_node_drop_constraint_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(emit_rel_drop_constraint_ddl, m)?)?;
    m.add_function(wrap_pyfunction!(canonical_vector_index_name, m)?)?;
    m.add_function(wrap_pyfunction!(canonical_fulltext_index_name, m)?)?;
    m.add_function(wrap_pyfunction!(adapt_tantivy_query, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_fulltext_search, m)?)?;
    m.add_function(wrap_pyfunction!(introspect_schema_json, m)?)?;
    m.add_function(wrap_pyfunction!(diff_schemas_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_status_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_plan_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_plan_offline_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_apply_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_lint_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_validate_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_drift_json, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_acquire_lock, m)?)?;
    m.add_function(wrap_pyfunction!(migrate_release_lock, m)?)?;
    m.add_function(wrap_pyfunction!(load_project_config_json, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_project_connection_json, m)?)?;
    m.add_function(wrap_pyfunction!(inspect_native_params, m)?)?;
    m.add_function(wrap_pyfunction!(inspect_native_wire, m)?)?;
    ident::register(m)?;
    lex::register(m)?;
    m.add_function(wrap_pyfunction!(errors::redact_uri_credentials, m)?)?;
    m.add_function(wrap_pyfunction!(errors::redact_libpq_dsn, m)?)?;
    m.add_function(wrap_pyfunction!(errors::redact_connection_credentials, m)?)?;
    m.add_function(wrap_pyfunction!(errors::mask_uri_password, m)?)?;
    m.add_class::<uri::PyParsedUri>()?;
    m.add_class::<PyQueryBuilder>()?;
    m.add_class::<PyAstExpr>()?;
    m.add_class::<PyArrowStream>()?;
    m.add_class::<PyServerInfo>()?;
    m.add_class::<PyNotificationPosition>()?;
    m.add_class::<PyQueryNotification>()?;
    m.add_class::<PyNativeQueryResult>()?;
    m.add_class::<PyNativeResultStream>()?;
    m.add_class::<PyCancelHandle>()?;
    m.add_class::<PyNativeClient>()?;
    m.add_class::<PyNativeTransaction>()?;
    m.add_class::<PyNativeCircuitRouter>()?;
    m.add_class::<PyUnitOfWork>()?;
    m.add_class::<PyUnitOfWorkScope>()?;
    m.add_class::<PyModelBinding>()?;
    m.add_class::<PyNativeSchemaRegistry>()?;
    m.add("VoyagerError", m.py().get_type::<VoyagerError>())?;
    // pyo3::create_exception! generates a standard PyErr type whose C-level tp_init rejects keyword arguments.
    // We install a custom Python __init__ so callers can instantiate VoyagerError(message, code="...") ergonomics.
    // `skipped` is initialized to an empty list on every instance; schema helpers replace it with the
    // statements skipped on Neo4j Community. The class-level default also covers errors raised from Rust,
    // which bypass this Python __init__.
    let cause_kinds = PyDict::new(m.py());
    for (code, kind) in voyager_ogm::error::DIAGNOSTIC_CAUSE_KINDS {
        cause_kinds.set_item(*code, *kind)?;
    }
    m.add("_VOYAGER_CAUSE_KINDS", cause_kinds)?;
    m.py().run(
        c"import types as _types\n_cause_kind_map = _types.MappingProxyType(dict(_VOYAGER_CAUSE_KINDS))\ndel _VOYAGER_CAUSE_KINDS\ndel _types\ndef _init(self, message='', *args, code=None, context=None, docs_url=None, path=None, skipped=None, **kwargs):\n    \"\"\"Initialize VoyagerError with a message, code, and diagnostic metadata.\"\"\"\n    super(VoyagerError, self).__init__(message, *args, **kwargs)\n    self.code = code\n    self.severity = 'error'\n    self.context = dict(context) if context is not None else {}\n    self.docs_url = docs_url\n    self.path = path\n    self.skipped = list(skipped) if skipped is not None else []\ndef _cause_kind(self, _map=_cause_kind_map):\n    \"\"\"Returns the cause-kind label for this error code, or None.\"\"\"\n    if isinstance(self.code, str):\n        return _map.get(self.code)\n    return None\ndel _cause_kind_map\nVoyagerError.__init__ = _init\nVoyagerError.code = None\nVoyagerError.severity = 'error'\nVoyagerError.context = {}\nVoyagerError.docs_url = None\nVoyagerError.path = None\nVoyagerError.skipped = []\nVoyagerError.statement = None\nVoyagerError.hint = None\nVoyagerError.position = None\nVoyagerError.cause_kind = property(_cause_kind)\ndel _init, _cause_kind\nclass VoyagerTransactionError(VoyagerError, RuntimeError):\n    \"\"\"Voyager OGM transaction lifecycle or fail-fast error.\"\"\"\n",
        Some(&m.dict()),
        None,
    )?;
    m.add("__version__", voyager_ogm::VERSION)?;
    m.add("QUERY_SPEC_VERSION", voyager_ogm::spec::SPEC_VERSION)?;
    m.add("QUERY_SPEC_REVISION", voyager_ogm::spec::SPEC_REVISION)?;
    m.add(
        "VOYAGER_META_TYPE",
        voyager_drivers::value::VOYAGER_META_TYPE,
    )?;
    m.add(
        "VOYAGER_META_ENCODING",
        voyager_drivers::value::VOYAGER_META_ENCODING,
    )?;
    m.add(
        "VOYAGER_META_KIND",
        voyager_drivers::value::VOYAGER_META_KIND,
    )?;
    m.add(
        "ARROW_EXTENSION_NAME",
        voyager_drivers::value::ARROW_EXTENSION_NAME,
    )?;
    m.add(
        "ARROW_UUID_EXTENSION",
        voyager_drivers::value::ARROW_UUID_EXTENSION,
    )?;
    m.add("META_TYPE_DATE", voyager_drivers::value::META_TYPE_DATE)?;
    m.add("META_TYPE_TIME", voyager_drivers::value::META_TYPE_TIME)?;
    m.add(
        "META_TYPE_TIME_TZ",
        voyager_drivers::value::META_TYPE_TIME_TZ,
    )?;
    m.add(
        "META_TYPE_LOCAL_DATETIME",
        voyager_drivers::value::META_TYPE_LOCAL_DATETIME,
    )?;
    m.add(
        "META_TYPE_DATETIME_TZ",
        voyager_drivers::value::META_TYPE_DATETIME_TZ,
    )?;
    m.add(
        "META_TYPE_DURATION",
        voyager_drivers::value::META_TYPE_DURATION,
    )?;
    m.add(
        "META_TYPE_DECIMAL",
        voyager_drivers::value::META_TYPE_DECIMAL,
    )?;
    m.add("META_TYPE_UUID", voyager_drivers::value::META_TYPE_UUID)?;
    m.add(
        "META_TYPE_HUGEINT",
        voyager_drivers::value::META_TYPE_HUGEINT,
    )?;
    m.add("META_TYPE_POINT", voyager_drivers::value::META_TYPE_POINT)?;
    m.add("META_TYPE_JSON", voyager_drivers::value::META_TYPE_JSON)?;
    m.add(
        "META_ENCODING_JSON",
        voyager_drivers::value::META_ENCODING_JSON,
    )?;
    m.add("META_KIND_NODE", voyager_drivers::value::META_KIND_NODE)?;
    m.add(
        "META_KIND_RELATIONSHIP",
        voyager_drivers::value::META_KIND_RELATIONSHIP,
    )?;
    m.add("META_KIND_PATH", voyager_drivers::value::META_KIND_PATH)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_query_result_reports_age_columns() {
        let batch = arrow_array::RecordBatch::new_empty(Arc::new(arrow_schema::Schema::empty()));
        let result = PyNativeQueryResult {
            stream: PyArrowStream::from_batch(batch),
            columns: vec!["n".to_string(), "age".to_string()],
            summary: voyager_drivers::QuerySummary::empty(),
            age_columns: vec![false, true],
            last_bookmark: None,
        };
        assert!(result.has_age_columns());
    }

    #[test]
    fn native_query_result_without_age_columns_is_plain_arrow() {
        let batch = arrow_array::RecordBatch::new_empty(Arc::new(arrow_schema::Schema::empty()));
        let result = PyNativeQueryResult {
            stream: PyArrowStream::from_batch(batch),
            columns: vec!["n".to_string()],
            summary: voyager_drivers::QuerySummary::empty(),
            age_columns: Vec::new(),
            last_bookmark: None,
        };
        assert!(!result.has_age_columns());
    }
}
