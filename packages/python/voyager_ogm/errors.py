"""Structured errors, warnings, and diagnostic codes for Voyager OGM.

All symbolic diagnostic codes declared here are verified in CI against
`spec/diagnostics/registry.toml` by `just diagnostics-check`.
"""

from __future__ import annotations

import re
import warnings
from typing import Any

from voyager_ogm._voyager_rs import VoyagerError

#: All registered Voyager OGM error codes (synced 1:1 with `spec/diagnostics/registry.toml`).
ERROR_CODES: frozenset[str] = frozenset(
    {
        "UNSUPPORTED_DIALECT",
        "UNSUPPORTED_FEATURE",
        "UNKNOWN_NODE_LABEL",
        "UNKNOWN_RELATIONSHIP_TYPE",
        "PROPERTY_TYPE_MISMATCH",
        "UNDECLARED_PROPERTY",
        "INCOMPATIBLE_ENDPOINTS",
        "UNSUPPORTED_TOPOLOGY_VERSION",
        "INVALID_CLAUSE",
        "INVALID_SPEC",
        "INVALID_NODE_HANDLE",
        "MISSING_FIELD",
        "AST_INVARIANT_VIOLATION",
        "EMISSION_ERROR",
        "CLAIMED_SIZE_EXCEEDS_BUFFER",
        "MISSING_COORDINATES",
        "CONNECTION_FAILED",
        "AUTHENTICATION_FAILED",
        "POOL_EXHAUSTED",
        "TIMEOUT",
        "PROTOCOL_ERROR",
        "TLS_ERROR",
        "CLOSED",
        "INVALID_URI",
        "EXECUTION_ERROR",
        "ARROW_ERROR",
        "TRANSACTION_ERROR",
        "SCHEMA_ERROR",
        "IO_ERROR",
        "INTERNAL_ERROR",
        "SCHEMA_VALIDATION_ERROR",
        "FIELD_CONSTRAINT_ERROR",
        "DUCKDB_MULTISTATEMENT_PARAMS",
    }
)

#: All registered Voyager OGM warning codes (synced 1:1 with `spec/diagnostics/registry.toml`).
WARNING_CODES: frozenset[str] = frozenset(
    {
        "DUCKDB_UNION_POLARS_FALLBACK",
        "UNRESOLVED_TYPE_ANNOTATION",
        "UNIT_OF_WORK_IDENTITY_MAP_DISABLED",
        "RUNTIME_PARAM_KEY_COLLISION",
    }
)

#: Union of all registered error and warning codes.
DIAGNOSTIC_CODES: frozenset[str] = ERROR_CODES | WARNING_CODES


class SchemaValidationError(VoyagerError):
    """Raised when a graph entity or query topology fails schema validation."""

    def __init__(
        self,
        message: str = "",
        *args: Any,
        code: str = "SCHEMA_VALIDATION_ERROR",
        context: dict[str, Any] | None = None,
        docs_url: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            message,
            *args,
            code=code,
            context=context,
            docs_url=docs_url,
            **kwargs,
        )


class FieldConstraintError(SchemaValidationError, ValueError):
    """Raised when a field value violates declared field constraints.

    Attributes:
        model: Model class or model name.
        model_name: String name of the model.
        field: Property name.
        constraint: Name of the constraint violated ('pattern', 'ge', 'gt', 'le', 'lt', 'min_length', 'max_length', 'choices').
        value: The offending value.
    """

    def __init__(
        self,
        model: type | str | None,
        field: str,
        constraint: str,
        value: Any,
        message: str | None = None,
    ) -> None:
        self.model = model
        self.model_name = getattr(model, "__name__", str(model)) if model is not None else ""
        self.field = field
        self.constraint = constraint
        self.value = value
        if message is None:
            prefix = f"{self.model_name}.{field}" if self.model_name else field
            message = f"{prefix}: value {value!r} violates {constraint} constraint"
        super().__init__(
            message,
            code="FIELD_CONSTRAINT_ERROR",
            context={
                "model": self.model_name,
                "field": field,
                "constraint": constraint,
            },
        )


class VoyagerWarning(UserWarning):
    """Base class for all coded Voyager OGM warnings."""


class VoyagerValueWarning(VoyagerWarning):
    """Warning emitted for lossy or fallback value/Arrow/Polars conversions."""


class VoyagerSchemaWarning(VoyagerWarning):
    """Warning emitted for schema reflection, annotation, or DDL fallbacks."""


class VoyagerQueryWarning(VoyagerWarning):
    """Warning emitted for query compilation, parameter binding, or AST caveats."""


class VoyagerDriverWarning(VoyagerWarning):
    """Warning emitted for driver, bridge, or transport fallbacks."""


class VoyagerTxWarning(VoyagerWarning):
    """Warning emitted for transaction or unit-of-work lifecycle caveats."""


WARNING_CLASSES_BY_AREA: dict[str, type[VoyagerWarning]] = {
    "value": VoyagerValueWarning,
    "schema": VoyagerSchemaWarning,
    "query": VoyagerQueryWarning,
    "driver": VoyagerDriverWarning,
    "bridge": VoyagerDriverWarning,
    "tx": VoyagerTxWarning,
}


def format_diagnostic(
    code: str,
    message: str,
    *,
    cause: str | None = None,
    fix: str | None = None,
    docs_url: str | None = None,
) -> str:
    """Formats a diagnostic message following Voyager's standard message anatomy.

    Order: `[CODE] <what happened>. Cause: <why>. Fix: <how to fix it>. (<docs_url>)`
    """
    parts = [f"[{code}] {message.rstrip('.')}."]
    if cause:
        parts.append(f"Cause: {cause.rstrip('.')}.")
    if fix:
        parts.append(f"Fix: {fix.rstrip('.')}.")
    if docs_url:
        parts.append(f"Docs: {docs_url}")
    return " ".join(parts)


def emit_warning(
    code: str,
    message: str,
    *,
    category: type[VoyagerWarning] | None = None,
    area: str | None = None,
    cause: str | None = None,
    fix: str | None = None,
    docs_url: str | None = None,
    stacklevel: int = 2,
) -> None:
    """Emits a coded Voyager warning formatted with a `[CODE]` prefix."""
    if category is None:
        category = WARNING_CLASSES_BY_AREA.get(area or "", VoyagerWarning)
    formatted = format_diagnostic(code, message, cause=cause, fix=fix, docs_url=docs_url)
    warnings.warn(formatted, category, stacklevel=stacklevel)


def silence_warning(code: str) -> None:
    """Silences a specific coded `VoyagerWarning` without affecting other warnings.

    Args:
        code: Symbolic warning code from `WARNING_CODES` (e.g.
            `"DUCKDB_UNION_POLARS_FALLBACK"`).

    Raises:
        ValueError: If `code` is empty or not a valid symbolic code string.
    """
    if not isinstance(code, str) or not code.strip():
        raise ValueError("silence_warning(code) requires a non-empty warning code string.")
    warnings.filterwarnings(
        "ignore",
        message=rf"^\[{re.escape(code)}\]\s",
        category=VoyagerWarning,
    )


_SQLSTATE_RE = re.compile(r"\(SQLSTATE\s+([0-9A-Z]{5})\)")
_NEO4J_CODE_RE = re.compile(r"\b(Neo\.[A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)+)\b")


def extract_native_error_code(exc: BaseException) -> str | None:
    """Extracts a database-native error code (SQLSTATE or Neo4j status) from a driver exception.

    Returns ``None`` if no native diagnostic code is available. Never inspects or returns
    credentials, URIs, or query parameter values.
    """
    for attr in ("sqlstate", "pgcode"):
        val = getattr(exc, attr, None)
        if isinstance(val, str) and val.strip():
            return val.strip()

    diag = getattr(exc, "diag", None)
    if diag is not None:
        diag_state = getattr(diag, "sqlstate", None)
        if isinstance(diag_state, str) and diag_state.strip():
            return diag_state.strip()

    code_attr = getattr(exc, "code", None)
    if isinstance(code_attr, str) and code_attr.strip():
        return code_attr.strip()

    text = str(exc)
    pg_match = _SQLSTATE_RE.search(text)
    if pg_match is not None:
        return pg_match.group(1)
    neo_match = _NEO4J_CODE_RE.search(text)
    if neo_match is not None:
        return neo_match.group(1)
    return None


def wrap_driver_error(
    exc: BaseException,
    *,
    code: str = "EXECUTION_ERROR",
    message: str | None = None,
    cause: str | None = None,
    fix: str | None = None,
    engine: str | None = None,
    backend: str | None = None,
    dialect: str | None = None,
    extra_context: dict[str, Any] | None = None,
) -> VoyagerError:
    """Wraps a driver exception in a `VoyagerError` with `__cause__` and structured `.context`.

    Automatically extracts `native_code` (SQLSTATE or Neo4j status code) from ``exc`` when
    present. Callers should raise the returned error with ``raise wrap_driver_error(...) from exc``.
    """
    ctx: dict[str, Any] = {}
    if engine is not None:
        ctx["engine"] = engine
    if backend is not None:
        ctx["backend"] = backend
    if dialect is not None:
        ctx["dialect"] = dialect
    native_code = extract_native_error_code(exc)
    if native_code is not None:
        ctx["native_code"] = native_code
    if extra_context:
        ctx.update(extra_context)

    summary = message if message is not None else str(exc)
    formatted = (
        format_diagnostic(code, summary, cause=cause, fix=fix)
        if (cause is not None or fix is not None)
        else summary
    )
    err = VoyagerError(formatted, code=code, context=ctx, docs_url=None)
    err.__cause__ = exc
    return err


__all__ = [
    "DIAGNOSTIC_CODES",
    "ERROR_CODES",
    "FieldConstraintError",
    "SchemaValidationError",
    "VoyagerDriverWarning",
    "VoyagerError",
    "VoyagerQueryWarning",
    "VoyagerSchemaWarning",
    "VoyagerTxWarning",
    "VoyagerValueWarning",
    "VoyagerWarning",
    "WARNING_CLASSES_BY_AREA",
    "WARNING_CODES",
    "emit_warning",
    "extract_native_error_code",
    "format_diagnostic",
    "silence_warning",
    "wrap_driver_error",
]
