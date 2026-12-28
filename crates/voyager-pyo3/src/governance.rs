//! PyO3 bindings for statement classification and guardrail evaluation.

use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyByteArray, PyBytes, PyDict, PyIterator, PyList, PyMemoryView, PyString, PyTuple,
};
use voyager_lex::LexErrorKind;
use voyager_ogm::ErrorCode;
use voyager_ogm::governance::{
    BoundParamSafety, CompiledMetadata, CopyStreamingKind, GovernanceTarget, ParamSafetyLookup,
    StatementClass, StatementVerdict, Strictness, VerdictReason, classify_compiled,
    classify_statement, evaluate_policy,
};

use crate::errors::{build_py_err, make_input_value_err, prepare_err};

fn parse_governance_target(
    raw: &str,
    standard_conforming_strings: bool,
) -> PyResult<GovernanceTarget> {
    let parsed: GovernanceTarget = raw
        .parse()
        .map_err(|err: voyager_ogm::Error| make_input_value_err(err.to_string()))?;
    Ok(match parsed {
        GovernanceTarget::PostgresPgq { .. } => GovernanceTarget::PostgresPgq {
            standard_conforming_strings,
        },
        GovernanceTarget::Age { .. } => GovernanceTarget::Age {
            standard_conforming_strings,
        },
        other => other,
    })
}

fn statement_class_name(class: StatementClass) -> &'static str {
    match class {
        StatementClass::Read => "Read",
        StatementClass::ReadPrefixedWrite => "ReadPrefixedWrite",
        StatementClass::GraphPatternWrite => "GraphPatternWrite",
        StatementClass::StandaloneWrite => "StandaloneWrite",
        StatementClass::Schema => "Schema",
        StatementClass::Procedure => "Procedure",
        StatementClass::Destructive => "Destructive",
        StatementClass::Unknown => "Unknown",
        _ => "Unknown",
    }
}

fn copy_streaming_name(kind: CopyStreamingKind) -> &'static str {
    match kind {
        CopyStreamingKind::FromStdin => "from_stdin",
        CopyStreamingKind::ToStdout => "to_stdout",
        _ => "unknown",
    }
}

fn lex_error_name(kind: LexErrorKind) -> &'static str {
    match kind {
        LexErrorKind::UnterminatedString => "unterminated_string",
        LexErrorKind::UnterminatedQuotedIdent => "unterminated_quoted_ident",
        LexErrorKind::UnterminatedDollarQuote => "unterminated_dollar_quote",
        LexErrorKind::UnterminatedBlockComment => "unterminated_block_comment",
        LexErrorKind::InputTooLarge => "input_too_large",
        _ => "unknown",
    }
}

/// Splits a [`VerdictReason`] into its variant name, optional text detail and
/// optional byte offset (set only for `LexicalError`).
fn reason_parts(reason: &VerdictReason) -> (&'static str, Option<String>, Option<u32>) {
    let text = |value: &str| Some(value.to_string());
    match reason {
        VerdictReason::KnownReadKeyword(kw) => ("KnownReadKeyword", text(kw), None),
        VerdictReason::KnownReadProcedure(name) => ("KnownReadProcedure", text(name), None),
        VerdictReason::DuckDbAllowedStatement(kw) => ("DuckDbAllowedStatement", text(kw), None),
        VerdictReason::PlanOnlyExplain => ("PlanOnlyExplain", None, None),
        VerdictReason::ReadPrefixedMutation(kw) => ("ReadPrefixedMutation", text(kw), None),
        VerdictReason::GraphPatternMutation(kw) => ("GraphPatternMutation", text(kw), None),
        VerdictReason::StandaloneMutation(kw) => ("StandaloneMutation", text(kw), None),
        VerdictReason::SchemaClause(kw) => ("SchemaClause", text(kw), None),
        VerdictReason::DestructiveClause(kw) => ("DestructiveClause", text(kw), None),
        VerdictReason::DestructiveSetErasure => ("DestructiveSetErasure", None, None),
        VerdictReason::DestructiveCteOrMainVerb(kw) => ("DestructiveCteOrMainVerb", text(kw), None),
        VerdictReason::DestructiveProcedure(name) => ("DestructiveProcedure", text(name), None),
        VerdictReason::MutatingProcedure(name) => ("MutatingProcedure", text(name), None),
        VerdictReason::UnknownProcedure(name) => ("UnknownProcedure", text(name), None),
        VerdictReason::DestructiveCatalogFunction(name) => {
            ("DestructiveCatalogFunction", text(name), None)
        }
        VerdictReason::ExplainAnalyzeMutation(kw) => ("ExplainAnalyzeMutation", text(kw), None),
        VerdictReason::ReadOnlyDisallowedStatement(kw) => {
            ("ReadOnlyDisallowedStatement", text(kw), None)
        }
        VerdictReason::UnsupportedCopyStreaming(kind) => (
            "UnsupportedCopyStreaming",
            text(copy_streaming_name(*kind)),
            None,
        ),
        VerdictReason::DynamicExecutionBlock(kw) => ("DynamicExecutionBlock", text(kw), None),
        VerdictReason::MalformedExplainOptions => ("MalformedExplainOptions", None, None),
        VerdictReason::LexicalError { kind, offset } => {
            ("LexicalError", text(lex_error_name(*kind)), Some(*offset))
        }
        VerdictReason::LexicalAnomaly(label) => ("LexicalAnomaly", text(label), None),
        VerdictReason::UnrecognizedLeadingToken => ("UnrecognizedLeadingToken", None, None),
        VerdictReason::RecursionLimitExceeded => ("RecursionLimitExceeded", None, None),
        _ => ("Unknown", None, None),
    }
}

fn verdict_to_py_dict<'py>(
    verdict: &StatementVerdict,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    result.set_item("class", statement_class_name(verdict.class))?;
    let (reason_kind, reason_detail, reason_offset) = reason_parts(&verdict.reason);
    let reason = PyDict::new(py);
    reason.set_item("kind", reason_kind)?;
    reason.set_item("detail", reason_detail)?;
    reason.set_item("offset", reason_offset)?;
    result.set_item("reason", reason)?;
    result.set_item(
        "copy_streaming",
        verdict.copy_streaming.map(copy_streaming_name),
    )?;
    result.set_item(
        "lexical_error",
        verdict
            .lexical_error
            .map(|(kind, offset)| (lex_error_name(kind), offset)),
    )?;
    result.set_item("contains_mutation", verdict.contains_mutation)?;
    result.set_item("contains_destructive", verdict.contains_destructive)?;
    result.set_item("contains_schema", verdict.contains_schema)?;
    result.set_item("recognized", verdict.recognized)?;
    result.set_item("mutation_clause", verdict.mutation_clause)?;
    result.set_item("destructive_clause", verdict.destructive_clause)?;
    result.set_item("read_only_disallowed", verdict.read_only_disallowed)?;
    result.set_item(
        "metadata_unknown_mutation",
        verdict.metadata_unknown_mutation,
    )?;
    result.set_item(
        "metadata_unknown_destructive",
        verdict.metadata_unknown_destructive,
    )?;
    Ok(result)
}

struct PyParamSafety<'a, 'py> {
    mapping: &'a Bound<'py, PyAny>,
}

struct CollectionAbcs {
    mapping_cls: Py<PyAny>,
    sequence_cls: Py<PyAny>,
}

static COLLECTION_ABCS: PyOnceLock<CollectionAbcs> = PyOnceLock::new();

fn collection_abcs<'py>(py: Python<'py>) -> PyResult<&'py CollectionAbcs> {
    COLLECTION_ABCS.get_or_try_init(py, || {
        let abc = py.import("collections.abc")?;
        Ok(CollectionAbcs {
            mapping_cls: abc.getattr("Mapping")?.unbind(),
            sequence_cls: abc.getattr("Sequence")?.unbind(),
        })
    })
}

fn py_value_safety(value: &Bound<'_, PyAny>) -> BoundParamSafety {
    py_value_safety_inner(value, 0)
}

fn py_value_safety_inner(value: &Bound<'_, PyAny>, depth: usize) -> BoundParamSafety {
    if depth > 64 || value.is_none() {
        return BoundParamSafety::NullableOrUnknown;
    }
    if let Ok(list) = value.cast::<PyList>() {
        for item in list.iter() {
            if matches!(
                py_value_safety_inner(&item, depth + 1),
                BoundParamSafety::NullableOrUnknown
            ) {
                return BoundParamSafety::NullableOrUnknown;
            }
        }
        return BoundParamSafety::NonNullScalarOrList;
    }
    if let Ok(tuple) = value.cast::<PyTuple>() {
        for item in tuple.iter() {
            if matches!(
                py_value_safety_inner(&item, depth + 1),
                BoundParamSafety::NullableOrUnknown
            ) {
                return BoundParamSafety::NullableOrUnknown;
            }
        }
        return BoundParamSafety::NonNullScalarOrList;
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        for (_, v) in dict.iter() {
            if matches!(
                py_value_safety_inner(&v, depth + 1),
                BoundParamSafety::NullableOrUnknown
            ) {
                return BoundParamSafety::NullableOrUnknown;
            }
        }
        return BoundParamSafety::NonNullMap;
    }
    if value.is_instance_of::<PyString>()
        || value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<PyByteArray>()
        || value.is_instance_of::<PyMemoryView>()
    {
        return BoundParamSafety::NonNullScalarOrList;
    }
    let py = value.py();
    let Ok(abcs) = collection_abcs(py) else {
        return BoundParamSafety::NullableOrUnknown;
    };
    if value
        .is_instance(abcs.mapping_cls.bind(py))
        .is_ok_and(|is_inst| is_inst)
    {
        let Ok(values) = value.call_method0("values") else {
            return BoundParamSafety::NullableOrUnknown;
        };
        let Ok(iter) = PyIterator::from_object(&values) else {
            return BoundParamSafety::NullableOrUnknown;
        };
        for item in iter {
            let Ok(item) = item else {
                return BoundParamSafety::NullableOrUnknown;
            };
            if matches!(
                py_value_safety_inner(&item, depth + 1),
                BoundParamSafety::NullableOrUnknown
            ) {
                return BoundParamSafety::NullableOrUnknown;
            }
        }
        return BoundParamSafety::NonNullMap;
    }
    if value
        .is_instance(abcs.sequence_cls.bind(py))
        .is_ok_and(|is_inst| is_inst)
    {
        let Ok(iter) = PyIterator::from_object(value) else {
            return BoundParamSafety::NullableOrUnknown;
        };
        for item in iter {
            let Ok(item) = item else {
                return BoundParamSafety::NullableOrUnknown;
            };
            if matches!(
                py_value_safety_inner(&item, depth + 1),
                BoundParamSafety::NullableOrUnknown
            ) {
                return BoundParamSafety::NullableOrUnknown;
            }
        }
        return BoundParamSafety::NonNullScalarOrList;
    }
    BoundParamSafety::NonNullScalarOrList
}

impl ParamSafetyLookup for PyParamSafety<'_, '_> {
    fn lookup(&self, name: &str) -> BoundParamSafety {
        match self.mapping.get_item(name) {
            Ok(val) => py_value_safety(&val),
            Err(_) => BoundParamSafety::NullableOrUnknown,
        }
    }
}

fn build_policy_py_err(
    code: ErrorCode,
    message: String,
    clause: Option<&str>,
    layer: &str,
    engine: Option<&str>,
) -> PyErr {
    let backend = if layer == "bridge" {
        Some("bridge")
    } else {
        None
    };
    let mut converted = prepare_err(code, message, None, backend, None, Vec::new(), false);
    if let Some(clause) = clause {
        converted.extra_context.push(("clause", clause.to_string()));
    }
    converted.extra_context.push(("layer", layer.to_string()));
    if let Some(eng) = engine {
        let trimmed = eng.trim();
        if !trimmed.is_empty() {
            converted
                .extra_context
                .push(("engine", trimmed.to_ascii_lowercase()));
        }
    }
    build_py_err(converted)
}

/// Classifies a raw statement's mutation footprint for bulk-plan and compatibility callers.
#[pyfunction]
#[pyo3(signature = (statement))]
pub(crate) fn classify_statement_mutations<'py>(
    statement: &str,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let verdict = classify_statement(statement, GovernanceTarget::Unknown);
    let result = PyDict::new(py);
    result.set_item("contains_mutation", verdict.contains_mutation)?;
    result.set_item(
        "contains_destructive_mutation",
        verdict.contains_destructive,
    )?;
    result.set_item("mutation_clause", verdict.mutation_clause)?;
    result.set_item("destructive_clause", verdict.destructive_clause)?;
    result.set_item("recognized", verdict.recognized)?;
    Ok(result)
}

/// Classifies a raw statement under `target` and returns its [`StatementVerdict`] fields.
///
/// `reason` is a dict `{"kind": str, "detail": str | None, "offset": int | None}`:
/// `kind` is the reason variant name, `detail` its clause, keyword, procedure
/// name, `COPY` direction or lexer error name, and `offset` the byte offset of a
/// `LexicalError`. `copy_streaming` is `"from_stdin"`, `"to_stdout"` or `None`;
/// `lexical_error` is `(error_name, byte_offset)` or `None`.
#[pyfunction]
#[pyo3(signature = (statement, target = "unknown", *, standard_conforming_strings = true))]
pub(crate) fn classify_statement_verdict<'py>(
    statement: &str,
    target: &str,
    standard_conforming_strings: bool,
    py: Python<'py>,
) -> PyResult<Bound<'py, PyDict>> {
    let gov_target = parse_governance_target(target, standard_conforming_strings)?;
    let verdict = classify_statement(statement, gov_target);
    verdict_to_py_dict(&verdict, py)
}

/// Enforces read-only and protected statement policy for a raw statement.
#[pyfunction]
#[pyo3(signature = (
    statement,
    target = "unknown",
    *,
    read_only = false,
    protected = false,
    allow_destructive = false,
    server_enforced_ro = false,
    standard_conforming_strings = true,
    engine = None,
    layer = "bridge"
))]
#[expect(
    clippy::too_many_arguments,
    reason = "matches Python bridge governance signature"
)]
pub(crate) fn enforce_statement_policy(
    statement: &str,
    target: &str,
    read_only: bool,
    protected: bool,
    allow_destructive: bool,
    server_enforced_ro: bool,
    standard_conforming_strings: bool,
    engine: Option<&str>,
    layer: &str,
) -> PyResult<()> {
    let gov_target = parse_governance_target(target, standard_conforming_strings)?;

    if read_only {
        let mut verdict = classify_statement(statement, gov_target);
        if !server_enforced_ro && gov_target != GovernanceTarget::DuckPgq {
            let dual = classify_statement(statement, GovernanceTarget::Unknown);
            verdict.merge_flag_only_verdict(&dual);
        }
        let needs_read_only_decision = !server_enforced_ro
            || verdict.lexical_error.is_some()
            || verdict.copy_streaming.is_some()
            || verdict.read_only_disallowed.is_some();
        if needs_read_only_decision
            && let Err(refusal) = evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: server_enforced_ro,
                },
            )
        {
            let clause = refusal
                .clause
                .or(verdict.destructive_clause)
                .or(verdict.mutation_clause)
                .or(verdict.read_only_disallowed)
                .unwrap_or("statement");
            let message = if server_enforced_ro {
                format!("query ({clause}) is refused on a read-only connection")
            } else {
                format!(
                    "read-only connection could not confirm server-enforced read mode; query ({clause}) cannot be proven read-only and is refused client-side"
                )
            };
            return Err(build_policy_py_err(
                refusal.code,
                message,
                Some(clause),
                layer,
                engine,
            ));
        }
    }

    if protected && !allow_destructive {
        let verdict = classify_statement(statement, gov_target);
        if let Err(refusal) = evaluate_policy(&verdict, Strictness::ProtectedRaw) {
            let clause = refusal.clause.unwrap_or("raw statement");
            let message =
                format!("destructive clause ({clause}) is blocked on a protected profile");
            return Err(build_policy_py_err(
                refusal.code,
                message,
                Some(clause),
                layer,
                engine,
            ));
        }
    }

    Ok(())
}

/// Enforces read-only and protected statement policy for a compiled statement and parameters.
#[pyfunction]
#[pyo3(signature = (
    statement,
    parameters,
    target = "unknown",
    *,
    contains_mutation = None,
    contains_destructive_mutation = None,
    mutation_clause = None,
    destructive_clause = None,
    read_only = false,
    protected = false,
    allow_destructive = false,
    server_enforced_ro = false,
    standard_conforming_strings = true,
    engine = None,
    layer = "client"
))]
#[expect(
    clippy::too_many_arguments,
    reason = "matches Python compiled governance signature"
)]
pub(crate) fn enforce_compiled_policy(
    statement: &str,
    parameters: &Bound<'_, PyAny>,
    target: &str,
    contains_mutation: Option<bool>,
    contains_destructive_mutation: Option<bool>,
    mutation_clause: Option<&str>,
    destructive_clause: Option<&str>,
    read_only: bool,
    protected: bool,
    allow_destructive: bool,
    server_enforced_ro: bool,
    standard_conforming_strings: bool,
    engine: Option<&str>,
    layer: &str,
) -> PyResult<()> {
    let gov_target = parse_governance_target(target, standard_conforming_strings)?;
    let lookup = PyParamSafety {
        mapping: parameters,
    };
    let metadata = CompiledMetadata::new()
        .with_contains_mutation(contains_mutation)
        .with_contains_destructive_mutation(contains_destructive_mutation)
        .with_mutation_clause(mutation_clause)
        .with_destructive_clause(destructive_clause);
    let verdict = classify_compiled(statement, gov_target, &lookup, metadata);

    if read_only {
        let mut ro_verdict = verdict.clone();
        if gov_target != GovernanceTarget::DuckPgq {
            let dual = classify_compiled(statement, GovernanceTarget::Unknown, &lookup, metadata);
            ro_verdict.merge_flag_only_verdict(&dual);
        }
        let needs_read_only_decision = !server_enforced_ro
            || contains_mutation == Some(true)
            || ro_verdict.lexical_error.is_some()
            || ro_verdict.copy_streaming.is_some()
            || ro_verdict.read_only_disallowed.is_some();
        if needs_read_only_decision
            && let Err(refusal) = evaluate_policy(
                &ro_verdict,
                Strictness::ReadOnly {
                    server_enforced: server_enforced_ro,
                },
            )
        {
            let clause = refusal
                .clause
                .or(ro_verdict.destructive_clause)
                .or(ro_verdict.mutation_clause)
                .or(ro_verdict.read_only_disallowed)
                .unwrap_or("mutation");
            let message =
                format!("Cannot execute mutating query ({clause}) on a read-only session");
            return Err(build_policy_py_err(
                refusal.code,
                message,
                Some(clause),
                layer,
                engine,
            ));
        }
    }

    if protected && !allow_destructive {
        let strictness = if contains_destructive_mutation.is_some() {
            Strictness::ProtectedCompiled {
                require_known_metadata: false,
            }
        } else {
            Strictness::ProtectedRaw
        };
        if let Err(refusal) = evaluate_policy(&verdict, strictness) {
            let clause = refusal.clause.unwrap_or("destructive clause");
            let message = format!(
                "Destructive clause ({clause}) is blocked on a protected session; pass allow_destructive=True to permit it"
            );
            return Err(build_policy_py_err(
                refusal.code,
                message,
                Some(clause),
                layer,
                engine,
            ));
        }
    }

    Ok(())
}
