"""Generated diagnostic code tables from `spec/diagnostics/registry.toml`.

Do not edit by hand; run `just diagnostics-gen` to regenerate.
"""

from __future__ import annotations

#: All registered Voyager OGM error codes (synced 1:1 with `spec/diagnostics/registry.toml`).
ERROR_CODES: frozenset[str] = frozenset(
    {
        "UNSUPPORTED_DIALECT",
        "UNSUPPORTED_FEATURE",
        "UNKNOWN_NODE_LABEL",
        "UNKNOWN_GRAPH",
        "UNKNOWN_RELATIONSHIP_TYPE",
        "PROPERTY_TYPE_MISMATCH",
        "INCOMPATIBLE_ENDPOINTS",
        "UNKNOWN_PROPERTY",
        "UNIQUE_VIOLATION",
        "NOT_NULL_VIOLATION",
        "UNKNOWN_DATABASE",
        "UNKNOWN_FUNCTION",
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
        "MISSING_CREDENTIALS",
        "EXECUTION_ERROR",
        "UNTERMINATED_QUERY_TEXT",
        "ARROW_ERROR",
        "TRANSACTION_ERROR",
        "SCHEMA_ERROR",
        "AMBIGUOUS_MODEL",
        "IO_ERROR",
        "INVALID_PATH",
        "INTERNAL_ERROR",
        "RECURSION_DEPTH_EXCEEDED",
        "FORKED_PROCESS_HANDLE",
        "CANCELLED",
        "UNSUPPORTED_OPTION",
        "MIGRATION_ERROR",
        "MIGRATION_CHECKSUM_MISMATCH",
        "MIGRATION_LOCKED",
        "MIGRATION_GUARDRAIL_BLOCKED",
        "MIGRATION_IN_PROGRESS",
        "MIGRATION_CHECK_FAILED",
        "CONFIG_ERROR",
        "UNTRUSTED_SCHEMA_COMMAND",
        "INVALID_SCHEMA",
        "READ_ONLY_UNSUPPORTED",
        "READ_ONLY_VIOLATION",
        "DESTRUCTIVE_OPERATION_BLOCKED",
        "POSTGRES_PGQ_UNAVAILABLE",
        "FMT_CHECK_FAILED",
        "NON_INTERACTIVE_PROMPT",
        "SCHEMA_VALIDATION_ERROR",
        "FIELD_CONSTRAINT_ERROR",
        "NO_ELEMENT_IDENTITY",
        "STALE_MODEL_BINDING",
        "BINDING_CONFLICT",
        "DUCKDB_MULTISTATEMENT_PARAMS",
        "INVALID_INPUT",
    }
)

#: Emitted Python `VoyagerWarning` codes (synced with `severity = "warning"`, `raised_as = "warning"`).
WARNING_CODES: frozenset[str] = frozenset(
    {
        "DUCKDB_UNION_POLARS_FALLBACK",
        "DUCKPGQ_DDL_NOT_TRANSACTIONAL",
        "UNRESOLVED_TYPE_ANNOTATION",
        "UNIT_OF_WORK_IDENTITY_MAP_DISABLED",
        "RUNTIME_PARAM_KEY_COLLISION",
        "DRIVER_OPTION_IGNORED",
        "MIGRATION_STEP_WARNING",
        "BRIDGE_CANCEL_UNSUPPORTED",
        "POSTGRES_PGQ_UNSUPPORTED",
        "ROW_LIMIT_REACHED",
        "PROFILE_GUARDRAIL_OVERRIDDEN",
    }
)

#: Report-only schema conformance diagnostic codes (`raised_as = "report"` in `registry.toml`).
CONFORMANCE_CODES: frozenset[str] = frozenset(
    {
        "UNKNOWN_RELATIONSHIP_TYPE",
        "UNDECLARED_PROPERTY",
        "UNSUPPORTED_TOPOLOGY_VERSION",
        "UNDIRECTED_TRAVERSAL",
    }
)

#: Report-only migration lint diagnostic codes (`raised_as = "report"`, `report_source = "migrations"` in `registry.toml`).
MIGRATION_LINT_CODES: frozenset[str] = frozenset(
    {
        "MISSING_CHECKSUM_MANIFEST",
        "EMPTY_REVISION",
        "MISSING_DOWNGRADE",
        "DESTRUCTIVE_UPGRADE_STEP",
        "UNSUPPORTED_BY_ENGINE",
    }
)

#: Union of all registered error, warning, conformance, and migration lint codes.
DIAGNOSTIC_CODES: frozenset[str] = (
    ERROR_CODES | WARNING_CODES | CONFORMANCE_CODES | MIGRATION_LINT_CODES
)
