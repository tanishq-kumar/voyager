"""Voyager OGM: Multi-Dialect, Vendor-Neutral Object-Graph Mapper."""

from typing import TYPE_CHECKING, Any

from voyager_ogm import expressions, fn, types
from voyager_ogm._voyager_rs import (
    QUERY_SPEC_REVISION,
    QUERY_SPEC_VERSION,
    ArrowStream,
    AstExpr,
    ModelBinding,
    NativeCircuitRouter,
    NativeClient,
    NativeQueryBuilder,
    NativeQueryResult,
    NativeSchemaRegistry,
    NotificationPosition,
    QueryNotification,
    ServerInfo,
    VoyagerError,
    VoyagerTransactionError,
    compile_query_from_spec,
    extract_topology_from_query,
    generate_synthetic_stream,
    version,
)
from voyager_ogm.analytics import to_networkx
from voyager_ogm.bridge import (
    AsyncDatabaseBridge,
    AsyncDuckDbBridge,
    AsyncFalkorDBBridge,
    AsyncMockBridge,
    AsyncNeo4jBoltBridge,
    AsyncPostgresBridge,
    AsyncRelateBridge,
    BulkExecutionResult,
    DatabaseBridge,
    DuckDbBridge,
    FalkorDBBridge,
    MockBridge,
    Neo4jBoltBridge,
    PostgresBridge,
    RelateBridge,
    create_bridge,
    register_bridge,
    validate_graph_name,
)
from voyager_ogm.bridges.base import QuerySummary
from voyager_ogm.config import (
    VoyagerConfig,
    configure,
    get_config,
    load_project_config,
    reset_config,
)
from voyager_ogm.entities import GraphNode, GraphPath, GraphRelationship, json_default
from voyager_ogm.errors import (
    CONFORMANCE_CODES,
    DIAGNOSTIC_CODES,
    ERROR_CODES,
    MIGRATION_LINT_CODES,
    WARNING_CODES,
    AmbiguousModelError,
    ReadOnlyViolation,
    VoyagerDriverWarning,
    VoyagerInputValueError,
    VoyagerMigrationWarning,
    VoyagerQueryWarning,
    VoyagerRuntimeError,
    VoyagerSchemaWarning,
    VoyagerTxWarning,
    VoyagerValueWarning,
    VoyagerWarning,
    silence_warning,
)
from voyager_ogm.expressions import (
    ANY_LABEL,
    STAR,
    AliasedExpr,
    BinaryExpr,
    CaseBuilder,
    CaseExpr,
    Expression,
    FunctionExpr,
    IdentExpr,
    LabelExpr,
    LabelPredicateExpr,
    ListCompExpr,
    ListLiteralExpr,
    LiteralExpr,
    MapLiteralExpr,
    MapProjectionExpr,
    ParamExpr,
    PatternCompExpr,
    PropExpr,
    SubqueryExpr,
    WildcardExpr,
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
    to_expression,
    wildcard,
)
from voyager_ogm.hybrid import AsyncHybridSession, HybridQuery, HybridSession
from voyager_ogm.ingestion import (
    BulkIngestionBatch,
    BulkIngestionPlan,
    chunk_dataframe,
    chunk_records,
    create_bulk_create_plan,
    create_bulk_create_rel_plan,
    create_bulk_merge_plan,
    create_csv_ingest_plan,
    create_csv_rel_ingest_plan,
    create_parquet_ingest_plan,
    create_parquet_rel_ingest_plan,
    ingest_csv,
    ingest_csv_relationships,
    ingest_parquet,
    ingest_parquet_relationships,
)
from voyager_ogm.loading import LoadOption, selectinload
from voyager_ogm.migrations import (
    MigrationRunner,
    Migrator,
    drift_report,
    lint_migrations,
    plan_migrations_offline,
    validate_migrations,
)
from voyager_ogm.models import (
    AliasProxy,
    BoundField,
    Field,
    FieldConstraintError,
    Mapped,
    Node,
    PredicateExpr,
    Relationship,
    RelationshipFrom,
    RelationshipTo,
    VectorProperty,
    alias,
    node,
    relationship,
    reset_alias_counters,
)
from voyager_ogm.query import (
    SPEC_VERSION,
    ColumnMeta,
    CompiledQuery,
    ConformanceDiagnostic,
    ConformanceReport,
    Path,
    Query,
    SchemaValidationError,
    explain,
    profile,
    validate_query,
)
from voyager_ogm.relationships import (
    AsyncRelationshipManager,
    RelationshipDescriptor,
    RelationshipManager,
)
from voyager_ogm.schema import (
    FullTextIndex,
    SchemaManager,
    SchemaRegistry,
    TextIndex,
    adapt_tantivy_query,
    canonical_fulltext_index_name,
    canonical_vector_index_name,
    fulltext_index,
    resolve_fulltext_search,
)
from voyager_ogm.schema_export import diff_schemas, export_schema, introspect_schema
from voyager_ogm.session import (
    AsyncSession,
    ExecutionResult,
    HookHandle,
    MappingsResult,
    Result,
    ScalarsResult,
    Session,
    SessionHealth,
)
from voyager_ogm.stream import AsyncResultStream, ResultStream
from voyager_ogm.streaming import (
    QueryResult,
    to_arrow,
    to_polars,
)
from voyager_ogm.transaction import AsyncTransaction, Transaction, TransactionSavepoint
from voyager_ogm.types import Duration, Json, Point, parse_iso_duration, to_iso_duration
from voyager_ogm.unit_of_work import SavepointContext, UnitOfWork
from voyager_ogm.viewer import GraphViewer, explore, show, view_graph, visualize_query

if TYPE_CHECKING:
    from voyager_ogm.sqlalchemy import (
        GraphRelationshipProperty,
        GraphTableClause,
        PropertyGraph,
        as_cte,
        graph_relationship,
        graph_table,
    )

    _HAS_SQLALCHEMY = True
else:
    try:
        from voyager_ogm.sqlalchemy import (
            GraphRelationshipProperty,
            GraphTableClause,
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
        "GraphRelationshipProperty",
        "GraphTableClause",
        "PropertyGraph",
        "as_cte",
        "graph_relationship",
        "graph_table",
    }
)
_SQLALCHEMY_INSTALL_HINT = 'pip install "voyager-ogm[sqlalchemy]"'


def __getattr__(name: str) -> Any:
    """Raises a clear ImportError for SQLAlchemy-only names when the extra is missing.

    Args:
        name: Attribute name requested from this package.

    Returns:
        The resolved attribute value when available.

    Raises:
        ImportError: If the attribute is SQLAlchemy-backed and SQLAlchemy is not installed.
        AttributeError: If the attribute does not exist.
    """
    if name in _SQLALCHEMY_EXPORTS and not _HAS_SQLALCHEMY:
        raise ImportError(
            f"{name} requires SQLAlchemy. Install the optional extra with: "
            f"{_SQLALCHEMY_INSTALL_HINT}"
        )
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

# Ergonomic Aliases
func = fn
func_ = fn
query = Query
GraphQuery = Query

__all__ = [
    "ANY_LABEL",
    "AliasProxy",
    "AmbiguousModelError",
    "AliasedExpr",
    "ArrowStream",
    "AstExpr",
    "AsyncDatabaseBridge",
    "AsyncDuckDbBridge",
    "AsyncFalkorDBBridge",
    "AsyncHybridSession",
    "AsyncMockBridge",
    "AsyncNeo4jBoltBridge",
    "AsyncPostgresBridge",
    "AsyncRelateBridge",
    "AsyncRelationshipManager",
    "AsyncResultStream",
    "AsyncSession",
    "AsyncTransaction",
    "BinaryExpr",
    "BoundField",
    "BulkExecutionResult",
    "BulkIngestionBatch",
    "BulkIngestionPlan",
    "CaseBuilder",
    "CaseExpr",
    "ColumnMeta",
    "CompiledQuery",
    "compile_query_from_spec",
    "ConformanceDiagnostic",
    "ConformanceReport",
    "DatabaseBridge",
    "DuckDbBridge",
    "Duration",
    "ExecutionResult",
    "Expression",
    "FalkorDBBridge",
    "Field",
    "FieldConstraintError",
    "FullTextIndex",
    "FunctionExpr",
    "GraphNode",
    "GraphPath",
    "GraphQuery",
    "GraphRelationship",
    "GraphViewer",
    "HookHandle",
    "HybridQuery",
    "HybridSession",
    "IdentExpr",
    "Json",
    "LabelExpr",
    "LabelPredicateExpr",
    "ListCompExpr",
    "ListLiteralExpr",
    "LiteralExpr",
    "LoadOption",
    "MapLiteralExpr",
    "MapProjectionExpr",
    "Mapped",
    "ModelBinding",
    "MappingsResult",
    "MigrationRunner",
    "Migrator",
    "MockBridge",
    "NativeCircuitRouter",
    "NativeClient",
    "NativeQueryBuilder",
    "NativeQueryResult",
    "NativeSchemaRegistry",
    "Neo4jBoltBridge",
    "Node",
    "NotificationPosition",
    "ParamExpr",
    "Path",
    "Point",
    "parse_iso_duration",
    "to_iso_duration",
    "PatternCompExpr",
    "PostgresBridge",
    "PredicateExpr",
    "PropExpr",
    "QUERY_SPEC_REVISION",
    "QUERY_SPEC_VERSION",
    "Query",
    "QueryNotification",
    "QueryResult",
    "QuerySummary",
    "ReadOnlyViolation",
    "RelateBridge",
    "Relationship",
    "RelationshipDescriptor",
    "RelationshipFrom",
    "RelationshipManager",
    "RelationshipTo",
    "Result",
    "ResultStream",
    "SavepointContext",
    "ScalarsResult",
    "SchemaManager",
    "SchemaRegistry",
    "SchemaValidationError",
    "ServerInfo",
    "Session",
    "SessionHealth",
    "SPEC_VERSION",
    "STAR",
    "SubqueryExpr",
    "TextIndex",
    "Transaction",
    "TransactionSavepoint",
    "UnitOfWork",
    "VoyagerConfig",
    "VoyagerDriverWarning",
    "VoyagerError",
    "VoyagerInputValueError",
    "VoyagerMigrationWarning",
    "VoyagerQueryWarning",
    "VoyagerRuntimeError",
    "VoyagerSchemaWarning",
    "VoyagerTransactionError",
    "VoyagerTxWarning",
    "VoyagerValueWarning",
    "VoyagerWarning",
    "CONFORMANCE_CODES",
    "DIAGNOSTIC_CODES",
    "ERROR_CODES",
    "MIGRATION_LINT_CODES",
    "WARNING_CODES",
    "silence_warning",
    "adapt_tantivy_query",
    "alias",
    "canonical_fulltext_index_name",
    "canonical_vector_index_name",
    "case",
    "chunk_dataframe",
    "chunk_records",
    "col",
    "configure",
    "create_bridge",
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
    "json_default",
    "explain",
    "explore",
    "diff_schemas",
    "drift_report",
    "export_schema",
    "introspect_schema",
    "lint_migrations",
    "load_project_config",
    "plan_migrations_offline",
    "validate_migrations",
    "expressions",
    "extract_topology_from_query",
    "fn",
    "fulltext_index",
    "func",
    "func_",
    "generate_synthetic_stream",
    "get_config",
    "has_label",
    "ident",
    "label",
    "list_comprehension",
    "lit",
    "map_",
    "node",
    "param",
    "pattern_comprehension",
    "profile",
    "prop",
    "query",
    "register_bridge",
    "relationship",
    "reset_alias_counters",
    "reset_config",
    "resolve_fulltext_search",
    "selectinload",
    "show",
    "to_arrow",
    "to_expression",
    "to_networkx",
    "to_polars",
    "types",
    "validate_graph_name",
    "validate_query",
    "VectorProperty",
    "version",
    "view_graph",
    "visualize_query",
    "WildcardExpr",
    "wildcard",
]

if _HAS_SQLALCHEMY:
    __all__ += [
        "GraphRelationshipProperty",
        "GraphTableClause",
        "PropertyGraph",
        "as_cte",
        "graph_relationship",
        "graph_table",
    ]
