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
    "format_diagnostic",
    "silence_warning",
]
