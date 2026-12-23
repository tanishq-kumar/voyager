"""Voyager OGM: Multi-Dialect, Vendor-Neutral Object-Graph Mapper."""

import importlib
import sys
import warnings
from typing import TYPE_CHECKING, Any

from voyager_ogm import expressions, fn, types
from voyager_ogm._voyager_rs import (
    NativeClient,
    ServerInfo,
    VoyagerError,
    VoyagerTransactionError,
    compile_query_from_spec,
    version,
)
from voyager_ogm.analytics import to_networkx
from voyager_ogm.bridges import (
    AsyncMockBridge,
    MockBridge,
    create_bridge,
)
from voyager_ogm.config import (
    VoyagerConfig,
    configure,
    get_config,
    load_project_config,
    reset_config,
)
from voyager_ogm.entities import GraphNode, GraphPath, GraphRelationship
from voyager_ogm.errors import (
    AmbiguousModelError,
    ReadOnlyViolation,
    VoyagerInputValueError,
    VoyagerRuntimeError,
    VoyagerWarning,
    silence_warning,
)
from voyager_ogm.expressions import (
    ANY_LABEL,
    STAR,
    Expression,
    case,
    col,
    has_label,
    ident,
    label,
    list_comprehension,
    lit,
    map_,
    param,
    pattern_comprehension,
    prop,
    wildcard,
)
from voyager_ogm.hybrid import AsyncHybridSession, HybridQuery, HybridSession
from voyager_ogm.loading import selectinload
from voyager_ogm.migrations import (
    MigrationRunner,
    drift_report,
    lint_migrations,
    plan_migrations_offline,
    validate_migrations,
)
from voyager_ogm.models import (
    Field,
    FieldConstraintError,
    Mapped,
    Node,
    Relationship,
    RelationshipFrom,
    RelationshipTo,
    VectorProperty,
    alias,
    node,
    relationship,
)
from voyager_ogm.query import (
    CompiledQuery,
    Path,
    Query,
    SchemaValidationError,
    explain,
    profile,
    validate_query,
)
from voyager_ogm.schema import (
    FullTextIndex,
    SchemaManager,
    SchemaRegistry,
)
from voyager_ogm.schema_export import diff_schemas, export_schema, introspect_schema
from voyager_ogm.session import (
    AsyncSession,
    ExecutionResult,
    Session,
)
from voyager_ogm.stream import AsyncResultStream, ResultStream
from voyager_ogm.transaction import AsyncTransaction, Transaction
from voyager_ogm.types import Duration, Json, Point
from voyager_ogm.viewer import GraphViewer, explore, show

if TYPE_CHECKING:
    from voyager_ogm.sqlalchemy import (
        PropertyGraph,
        as_cte,
        graph_relationship,
        graph_table,
    )

    _HAS_SQLALCHEMY = True
else:
    try:
        from voyager_ogm.sqlalchemy import (
            PropertyGraph,
            as_cte,
            graph_relationship,
            graph_table,
        )

        _HAS_SQLALCHEMY = True
    except ImportError:
        _HAS_SQLALCHEMY = False

_SQLALCHEMY_EXPORTS = frozenset(
    {
        "PropertyGraph",
        "as_cte",
        "graph_relationship",
        "graph_table",
    }
)
_SQLALCHEMY_BACKED_NAMES = _SQLALCHEMY_EXPORTS | frozenset(
    {
        "GraphRelationshipProperty",
        "GraphTableClause",
    }
)
_SQLALCHEMY_INSTALL_HINT = 'pip install "voyager-ogm[sqlalchemy]"'

# Names moved to their defining submodules in 0.6.0. Names that were exported
# from the top level in 0.5.x stay importable with a DeprecationWarning for one
# cycle; names introduced in 0.6.0 have no shim.
_DEPRECATED_IMPORT_MODULES: dict[str, frozenset[str]] = {
    "voyager_ogm._voyager_rs": frozenset(
        {
            "ArrowStream",
            "AstExpr",
            "NativeCircuitRouter",
            "NativeQueryBuilder",
            "NativeSchemaRegistry",
            "QUERY_SPEC_REVISION",
            "QUERY_SPEC_VERSION",
            "extract_topology_from_query",
            "generate_synthetic_stream",
        }
    ),
    "voyager_ogm.bridges": frozenset(
        {
            "AsyncDatabaseBridge",
            "AsyncDuckDbBridge",
            "AsyncFalkorDBBridge",
            "AsyncNeo4jBoltBridge",
            "AsyncPostgresBridge",
            "AsyncRelateBridge",
            "BulkExecutionResult",
            "DatabaseBridge",
            "DuckDbBridge",
            "FalkorDBBridge",
            "Neo4jBoltBridge",
            "PostgresBridge",
            "RelateBridge",
            "register_bridge",
            "validate_graph_name",
        }
    ),
    "voyager_ogm.entities": frozenset({"json_default"}),
    "voyager_ogm.errors": frozenset(
        {
            "CONFORMANCE_CODES",
            "DIAGNOSTIC_CODES",
            "ERROR_CODES",
            "VoyagerDriverWarning",
            "VoyagerQueryWarning",
            "VoyagerSchemaWarning",
            "VoyagerTxWarning",
            "VoyagerValueWarning",
            "WARNING_CODES",
        }
    ),
    "voyager_ogm.expressions": frozenset(
        {
            "AliasedExpr",
            "BinaryExpr",
            "CaseBuilder",
            "CaseExpr",
            "FunctionExpr",
            "IdentExpr",
            "LabelPredicateExpr",
            "ListCompExpr",
            "ListLiteralExpr",
            "LiteralExpr",
            "ParamExpr",
            "PatternCompExpr",
            "PropExpr",
            "SubqueryExpr",
            "to_expression",
        }
    ),
    "voyager_ogm.ingestion": frozenset(
        {
            "BulkIngestionBatch",
            "BulkIngestionPlan",
            "chunk_dataframe",
            "chunk_records",
            "create_bulk_create_plan",
            "create_bulk_create_rel_plan",
            "create_bulk_merge_plan",
            "create_csv_ingest_plan",
            "create_csv_rel_ingest_plan",
            "create_parquet_ingest_plan",
            "create_parquet_rel_ingest_plan",
            "ingest_csv",
            "ingest_csv_relationships",
            "ingest_parquet",
            "ingest_parquet_relationships",
        }
    ),
    "voyager_ogm.models": frozenset(
        {
            "AliasProxy",
            "BoundField",
            "PredicateExpr",
            "reset_alias_counters",
        }
    ),
    "voyager_ogm.query": frozenset(
        {
            "ColumnMeta",
            "ConformanceDiagnostic",
            "ConformanceReport",
        }
    ),
    "voyager_ogm.relationships": frozenset(
        {
            "AsyncRelationshipManager",
            "RelationshipDescriptor",
            "RelationshipManager",
        }
    ),
    "voyager_ogm.schema": frozenset(
        {
            "adapt_tantivy_query",
            "canonical_fulltext_index_name",
            "canonical_vector_index_name",
            "resolve_fulltext_search",
        }
    ),
    "voyager_ogm.session": frozenset(
        {
            "MappingsResult",
            "ScalarsResult",
            "SessionHealth",
        }
    ),
    "voyager_ogm.sqlalchemy": frozenset(
        {
            "GraphRelationshipProperty",
            "GraphTableClause",
        }
    ),
    "voyager_ogm.streaming": frozenset(
        {
            "QueryResult",
            "to_arrow",
            "to_polars",
        }
    ),
    "voyager_ogm.transaction": frozenset(
        {
            "TransactionSavepoint",
        }
    ),
    "voyager_ogm.types": frozenset(
        {
            "parse_iso_duration",
            "to_iso_duration",
        }
    ),
    "voyager_ogm.unit_of_work": frozenset(
        {
            "SavepointContext",
            "UnitOfWork",
        }
    ),
    "voyager_ogm.viewer": frozenset(
        {
            "visualize_query",
        }
    ),
}
_DEPRECATED_IMPORTS: dict[str, str] = {
    name: module for module, names in _DEPRECATED_IMPORT_MODULES.items() for name in names
}


def __getattr__(name: str) -> Any:
    """Resolves deprecated moved exports and missing SQLAlchemy extras.

    Args:
        name: Attribute name requested from this package.

    Returns:
        The resolved attribute value when available.

    Raises:
        ImportError: If the attribute is SQLAlchemy-backed and SQLAlchemy is not installed.
        AttributeError: If the attribute does not exist.
    """
    if name in _SQLALCHEMY_BACKED_NAMES and not _HAS_SQLALCHEMY:
        raise ImportError(
            f"{name} requires SQLAlchemy. Install the optional extra with: "
            f"{_SQLALCHEMY_INSTALL_HINT}"
        )
    module_name = _DEPRECATED_IMPORTS.get(name)
    if module_name is not None:
        caller = sys._getframe(1)
        try:
            from_import_probe = (
                caller.f_code.co_name == "_handle_fromlist"
                and caller.f_globals.get("__name__", "").startswith("importlib.")
            )
        finally:
            del caller
        if not from_import_probe:
            warnings.warn(
                f"Importing {name!r} from 'voyager_ogm' is deprecated; "
                f"import it from '{module_name}' instead.",
                DeprecationWarning,
                stacklevel=2,
            )
        return getattr(importlib.import_module(module_name), name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def _package_version() -> str:
    """Returns the installed PEP 440 distribution version, falling back to the Rust build version."""
    build_version = version()
    if "-" not in build_version:
        return build_version
    try:
        from importlib.metadata import PackageNotFoundError
        from importlib.metadata import version as distribution_version

        return distribution_version("voyager-ogm")
    except PackageNotFoundError:
        return build_version


__version__ = _package_version()

__all__ = [
    "ANY_LABEL",
    "AmbiguousModelError",
    "AsyncHybridSession",
    "AsyncMockBridge",
    "AsyncResultStream",
    "AsyncSession",
    "AsyncTransaction",
    "CompiledQuery",
    "Duration",
    "ExecutionResult",
    "Expression",
    "Field",
    "FieldConstraintError",
    "FullTextIndex",
    "GraphNode",
    "GraphPath",
    "GraphRelationship",
    "GraphViewer",
    "HybridQuery",
    "HybridSession",
    "Json",
    "Mapped",
    "MigrationRunner",
    "MockBridge",
    "NativeClient",
    "Node",
    "Path",
    "Point",
    "Query",
    "ReadOnlyViolation",
    "Relationship",
    "RelationshipFrom",
    "RelationshipTo",
    "ResultStream",
    "STAR",
    "SchemaManager",
    "SchemaRegistry",
    "SchemaValidationError",
    "ServerInfo",
    "Session",
    "Transaction",
    "VectorProperty",
    "VoyagerConfig",
    "VoyagerError",
    "VoyagerInputValueError",
    "VoyagerRuntimeError",
    "VoyagerTransactionError",
    "VoyagerWarning",
    "alias",
    "case",
    "col",
    "compile_query_from_spec",
    "configure",
    "create_bridge",
    "diff_schemas",
    "drift_report",
    "explain",
    "explore",
    "export_schema",
    "expressions",
    "fn",
    "get_config",
    "has_label",
    "ident",
    "introspect_schema",
    "label",
    "lint_migrations",
    "list_comprehension",
    "lit",
    "load_project_config",
    "map_",
    "node",
    "param",
    "pattern_comprehension",
    "plan_migrations_offline",
    "profile",
    "prop",
    "relationship",
    "reset_config",
    "selectinload",
    "show",
    "silence_warning",
    "to_networkx",
    "types",
    "validate_migrations",
    "validate_query",
    "version",
    "wildcard",
]

if _HAS_SQLALCHEMY:
    __all__ += [
        "PropertyGraph",
        "as_cte",
        "graph_relationship",
        "graph_table",
    ]
