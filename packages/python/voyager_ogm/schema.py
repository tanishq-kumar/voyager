"""Voyager OGM Schema & Graph Types DDL Engine.

Provides automated constraint generation, schema reflection, index management,
and Graph Types validation for openCypher (Neo4j / Memgraph), ISO GQL, and SQL:2023 PGQ.
All DDL statements are deterministically emitted via native voyager-ogm Rust emitters.
"""

from __future__ import annotations

import re
from collections.abc import Sequence
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Literal, NoReturn

from voyager_ogm._context import SessionContext, resolve_session_context
from voyager_ogm._voyager_rs import (
    NativeSchemaRegistry,
    VoyagerError,
    emit_cypher25_drop_graph_type_ddl,
    emit_cypher25_graph_type_ddl,
    emit_cypher_drop_node_ddl,
    emit_cypher_drop_rel_ddl,
    emit_cypher_node_ddl,
    emit_cypher_rel_ddl,
    emit_gql_alter_node_ddl,
    emit_gql_alter_rel_ddl,
    emit_gql_drop_graph_type_ddl,
    emit_gql_graph_type_ddl,
    emit_memgraph_drop_node_ddl,
    emit_memgraph_drop_rel_ddl,
    emit_memgraph_node_ddl,
    emit_memgraph_rel_ddl,
    emit_node_constraint_ddl,
    emit_node_drop_constraint_ddl,
    emit_node_drop_index_ddl,
    emit_node_index_ddl,
    emit_pgq_drop_property_graph_ddl,
    emit_pgq_property_graph_ddl,
    emit_pgq_schema_ddl,
    emit_rel_constraint_ddl,
    emit_rel_drop_constraint_ddl,
    emit_rel_drop_index_ddl,
    emit_rel_index_ddl,
    emit_table_ddl,
)
from voyager_ogm._voyager_rs import (
    adapt_tantivy_query as _native_adapt_tantivy_query,
)
from voyager_ogm._voyager_rs import (
    canonical_fulltext_index_name as _native_canonical_fulltext_index_name,
)
from voyager_ogm._voyager_rs import (
    canonical_vector_index_name as _native_canonical_vector_index_name,
)
from voyager_ogm._voyager_rs import (
    resolve_fulltext_search as _native_resolve_fulltext_search,
)
from voyager_ogm.errors import VoyagerInputValueError

if TYPE_CHECKING:
    from voyager_ogm.models import Node, Relationship
    from voyager_ogm.session import Session

# Ergonomic alias for the centralized thread-safe native schema registry
SchemaRegistry = NativeSchemaRegistry

_ENTERPRISE_ONLY_MARKER = "requires neo4j enterprise edition"

# DDL dialect families and aliases. Keep in sync with the shared alias table in
# `DdlDialect::parse_str` (crates/voyager-ogm/src/schema.rs), which also backs
# query compilation and the native index/constraint DDL emitters.
_CYPHER_DIALECTS = frozenset({"cypher", "cypher_25", "opencypher", "neo4j"})
_MEMGRAPH_DIALECTS = frozenset({"memgraph"})
_GQL_DIALECTS = frozenset({"gql", "iso_gql"})
_PGQ_DIALECTS = frozenset({"sql", "sql_pgq", "pgq", "postgres", "postgresql"})
_DUCKDB_DIALECTS = frozenset({"duckdb", "duckpgq", "duck_pgq"})
_AGE_DIALECTS = frozenset({"age", "apache_age", "postgres_age"})
_FALKORDB_DIALECTS = frozenset({"falkordb", "falkor"})
_DDL_DIALECT_CHOICES = (
    "cypher, cypher_25, memgraph, gql, sql_pgq, duckdb, falkordb, or age "
    "(including their documented aliases such as duck_pgq, postgres_age, "
    "opencypher, pgq, and apache_age)"
)

_NODE_CONSTRAINT_DETAIL_RE = re.compile(
    r"FOR\s+\(\w*:(?P<label>[^)\s]+)\)\s+REQUIRE\s+\w+\.(?P<property>\w+)\s+(?P<requirement>.+)$",
    re.IGNORECASE,
)
_REL_CONSTRAINT_DETAIL_RE = re.compile(
    r"FOR\s+\(\)-\[\w*:(?P<label>[^\]]+)\]-\(\)\s+REQUIRE\s+\w+\.(?P<property>\w+)\s+"
    r"(?P<requirement>.+)$",
    re.IGNORECASE,
)


def _is_enterprise_only_constraint_error(exc: BaseException) -> bool:
    """Returns True when a database error says the failed constraint needs Neo4j Enterprise.

    Both the Python Neo4j driver bridge and the native voyager-drivers client surface the
    server message, so matching the text covers both execution paths.
    """
    return _ENTERPRISE_ONLY_MARKER in str(exc).lower()


def _is_idempotent_ddl_error(exc: BaseException, dialect: str, is_drop: bool = False) -> bool:
    """Returns True if the database error indicates an idempotent DDL condition that can be safely absorbed."""
    msg = str(exc).lower()
    dialect_norm = dialect.lower()
    if dialect_norm == "memgraph":
        if is_drop:
            return any(
                p in msg
                for p in (
                    "does not exist",
                    "no such constraint",
                    "no such index",
                    "not found",
                    "cannot find",
                )
            )
        return any(
            p in msg
            for p in (
                "already exists",
                "already constrained",
                "already indexed",
                "there is an existing",
            )
        )
    if dialect_norm in _FALKORDB_DIALECTS:
        if is_drop:
            return any(p in msg for p in ("no such constraint", "no such index", "does not exist"))
        return any(p in msg for p in ("constraint already exists", "already indexed"))
    if dialect_norm in _PGQ_DIALECTS or dialect_norm in _DUCKDB_DIALECTS:
        # PostgreSQL has no ADD CONSTRAINT IF NOT EXISTS and DuckDB FTS pragmas
        # have no conditional form; absorb the documented duplicate/missing
        # object errors so a second apply/drop is a no-op.
        if is_drop:
            return "does not exist" in msg or "not found" in msg
        return "already exists" in msg or "already exists on table" in msg
    return False


def _constraint_kind_for_requirement(requirement: str) -> str | None:
    """Derives a human-readable constraint kind from a Cypher REQUIRE clause."""
    normalized = requirement.strip().rstrip(";").upper()
    if normalized.startswith("IS UNIQUE"):
        return "uniqueness"
    if normalized.startswith("IS NOT NULL") or normalized.startswith("ASSERT EXISTS"):
        return "existence"
    if normalized.startswith("::"):
        return "property type"
    return None


def _describe_skipped_constraint(statement: str) -> str:
    """Describes a skipped constraint statement using its label/type and property when parseable."""
    rel_match = _REL_CONSTRAINT_DETAIL_RE.search(statement)
    node_match = _NODE_CONSTRAINT_DETAIL_RE.search(statement)
    match = rel_match or node_match
    if match is None:
        return statement
    entity = "relationship type" if rel_match is not None else "label"
    kind = _constraint_kind_for_requirement(match.group("requirement"))
    kind_text = f" ({kind} constraint)" if kind else ""
    return (
        f"{entity} '{match.group('label')}', property '{match.group('property')}'"
        f"{kind_text}: {statement}"
    )


def _raise_enterprise_constraint_error(skipped: list[str], first_err: BaseException) -> NoReturn:
    """Raises one VoyagerError describing every constraint skipped on Neo4j Community."""
    count = len(skipped)
    label = "constraint statement" if count == 1 else "constraint statements"
    verb = "requires" if count == 1 else "require"
    outcome = "was" if count == 1 else "were"
    details = "\n".join(f"  - {_describe_skipped_constraint(stmt)}" for stmt in skipped)
    message = (
        f"{count} {label} {verb} Neo4j Enterprise Edition and {outcome} skipped; "
        f"the remaining constraints were applied:\n{details}"
    )
    from voyager_ogm.errors import wrap_driver_error

    error = wrap_driver_error(
        first_err,
        code="SCHEMA_ERROR",
        message=message,
        engine="neo4j",
        redact_dsn=True,
    )
    error.skipped = list(skipped)
    raise error from error.__cause__


def canonical_vector_index_name(label: str, prop: str, dialect: str = "cypher") -> str:
    """Returns the canonical deterministic vector index name for a given label and property across dialects.

    - Cypher / Memgraph / FalkorDB: `index_{label.lower()}_{prop.lower()}`
    - DuckDB / SQL / Apache AGE: `idx_{label.lower()}_{prop.lower()}_vector`

    Args:
        label: Entity node label or model name.
        prop: Vector property / column name.
        dialect: Target DDL dialect ('cypher', 'memgraph', 'falkordb', 'duckdb', etc.). Defaults to 'cypher'.

    Returns:
        Canonical index name string.
    """
    try:
        return _native_canonical_vector_index_name(label, prop, dialect)
    except Exception:
        # Pure-Python fallback for environments where the native Rust extension is unavailable.
        # NOTE: Keep this fallback in exact sync with `canonical_vector_index_name`
        # in `crates/voyager-ogm/src/schema.rs`.
        lbl = label.lower()
        prp = prop.lower()
        if dialect.lower() in ("duckdb", "sql", "postgres", "postgresql", "age", "apache_age"):
            return f"idx_{lbl}_{prp}_vector"
        return f"index_{lbl}_{prp}"


@dataclass
class FullTextIndex:
    """Declarative configuration for a full-text search index across one or more properties.

    Attributes:
        properties: List of property names (or a single property name) to index.
        name: Optional explicit index identifier name. If omitted, a canonical deterministic
            name is generated.
        analyzer: Full-text analyzer or language parser (e.g. 'standard', 'english').
            Defaults to 'standard'.

    Example:
        >>> class Article(Node):
        ...     __labels__ = ["Article"]
        ...     __fulltext_indexes__ = [
        ...         FullTextIndex(["title", "body"], name="article_fts", analyzer="english"),
        ...     ]
        ...     title: str
        ...     body: str
    """

    properties: list[str] | str
    name: str | None = None
    analyzer: str = "standard"

    def __post_init__(self) -> None:
        if isinstance(self.properties, str):
            self.properties = [self.properties]
        elif not isinstance(self.properties, list):
            self.properties = list(self.properties)
        if not self.properties:
            raise ValueError("FullTextIndex requires at least one property name")

    def to_dict(self) -> dict[str, Any]:
        """Converts to dictionary representation suitable for schema serialization."""
        return {
            "name": self.name,
            "properties": list(self.properties),
            "analyzer": self.analyzer,
        }


def canonical_fulltext_index_name(
    label_or_type: str,
    properties: list[str] | str,
    dialect: str = "cypher",
) -> str:
    """Returns the canonical deterministic full-text index name for a given label/type and properties across dialects.

    - Cypher / Memgraph / FalkorDB: `index_{label.lower()}_{props.lower()}`
    - DuckDB / SQL / Apache AGE: `idx_{label.lower()}_{props.lower()}_fts`

    Args:
        label_or_type: Entity node label or relationship type.
        properties: Single property name or list of property names.
        dialect: Target DDL dialect ('cypher', 'memgraph', 'falkordb', 'duckdb', etc.). Defaults to 'cypher'.

    Returns:
        Canonical full-text index name string.
    """
    props = [properties] if isinstance(properties, str) else list(properties)
    try:
        return _native_canonical_fulltext_index_name(label_or_type, props, dialect)
    except Exception:
        # Pure-Python fallback for environments where the native Rust extension is unavailable.
        # NOTE: Keep this fallback in exact sync with `canonical_fulltext_index_name`
        # in `crates/voyager-ogm/src/schema.rs`.
        lbl = label_or_type.lower()
        prp = "_".join(p.lower() for p in props)
        suffix = prp if prp else "fulltext"
        if dialect.lower() in ("duckdb", "sql", "postgres", "postgresql", "age", "apache_age"):
            return f"idx_{lbl}_{suffix}_fts"
        return f"index_{lbl}_{suffix}"


def adapt_tantivy_query(query: str, properties: Sequence[str] | None = None) -> str:
    """Adapts a Memgraph MAGE Tantivy query using the native quote-aware lexical scanner.

    Prefixes property field names with 'data.' while strictly preserving quoted literals,
    escaped characters, and existing namespaces.

    Args:
        query: User full-text search term or expression (e.g. 'title:Graph AND body:Search').
        properties: Optional sequence of property names to whitelist. If omitted or empty,
            all un-namespaced field names preceding ':' are adapted.

    Returns:
        Adapted query string with 'data.' prefixes applied.
    """
    props = list(properties) if properties else []
    try:
        return _native_adapt_tantivy_query(query, props)
    except Exception:
        return query


def resolve_fulltext_search(
    dialect: str,
    is_relationship: bool,
    target_name: str,
    falkordb_target: str,
    query_string: str,
    properties: Sequence[str] | None = None,
) -> dict[str, str]:
    """Resolves cross-dialect full-text procedure name, target arguments, and query adaptation.

    Args:
        dialect: Target graph database dialect ('cypher', 'memgraph', 'falkordb', etc.).
        is_relationship: True if querying a Relationship entity, False if querying a Node.
        target_name: Full-text index identifier name.
        falkordb_target: Node label or relationship type (used by FalkorDB).
        query_string: Search expression.
        properties: Optional property list for Tantivy namespace adaptation.

    Returns:
        Dictionary containing 'procedure', 'target_argument', 'query_string', and 'yield_entity'.
    """
    props = list(properties) if properties else []
    return _native_resolve_fulltext_search(
        dialect,
        is_relationship,
        target_name,
        falkordb_target,
        query_string,
        props,
    )


def _is_relationship_model(model: Any) -> bool:
    """Returns True if the model class or schema dict describes a Relationship entity."""
    return (
        hasattr(model, "__type__")
        or (
            hasattr(model, "__mro__")
            and any(b.__name__ == "Relationship" for b in getattr(model, "__mro__", []))
        )
        or (
            isinstance(model, dict)
            and any(
                k in model
                for k in (
                    "type_name",
                    "type_",
                    "type",
                    "source_labels",
                    "target_labels",
                    "from_labels",
                    "to_labels",
                )
            )
        )
    )


def _split_models(
    models: Sequence[type[Node] | type[Relationship] | dict[str, Any]],
) -> tuple[list[Any], list[Any]]:
    """Partitions a collection of models into (nodes, relationships)."""
    nodes: list[Any] = []
    rels: list[Any] = []
    for m in models:
        if _is_relationship_model(m):
            rels.append(m)
        else:
            nodes.append(m)
    return nodes, rels


def _node_labels(spec: Any) -> list[str]:
    """Returns a node spec's labels, whether it is a model class or a schema dict."""
    if isinstance(spec, dict):
        return [str(label) for label in spec.get("labels") or []]
    return [str(label) for label in getattr(spec, "__labels__", []) or []]


def _relationship_endpoint_labels(spec: Any) -> list[str]:
    """Returns a relationship spec's declared source and target labels."""
    if isinstance(spec, dict):
        sources = spec.get("source_labels") or spec.get("from_labels") or []
        targets = spec.get("target_labels") or spec.get("to_labels") or []
    else:
        sources = getattr(spec, "__source_labels__", []) or []
        targets = getattr(spec, "__target_labels__", []) or []
    return [str(label) for label in (*sources, *targets)]


def _add_pgq_endpoint_nodes(nodes: list[Any], rels: list[Any]) -> None:
    """Adds the registered endpoint node of every relationship to ``nodes`` in place.

    A relationship model alone does not carry its endpoint's primary key, so
    the property-graph emitter needs the endpoint node schema to reference the
    real key column. Schemas that cannot be resolved are left to the emitter's
    ``id`` fallback.
    """
    registry = SchemaRegistry.global_registry()
    known = {label for node in nodes for label in _node_labels(node)}
    for rel in rels:
        for label in _relationship_endpoint_labels(rel):
            if not label or label in known:
                continue
            binding = registry.resolve_signature([label])
            endpoint = (
                registry.get_node(binding.model_id or binding.name)
                if binding is not None
                else registry.get_node(label)
            )
            if endpoint is not None:
                nodes.append(endpoint)
                known.add(label)


def _resolve_model_specs(
    *models: type[Node] | type[Relationship] | dict[str, Any] | str,
) -> list[tuple[Literal["node", "rel"], Any]]:
    """Resolves model references (classes, registered names, or schema dicts) into (kind, spec) tuples.

    Args:
        *models: Model classes, registered string names, or schema dicts.

    Returns:
        List of ('node' | 'rel', spec) tuples ready for native Rust emitter delegation.
    """
    resolved: list[tuple[Literal["node", "rel"], Any]] = []
    reg = SchemaRegistry.global_registry()
    if not models:
        for ns in reg.node_schemas():
            resolved.append(("node", ns))
        for rs in reg.relationship_schemas():
            resolved.append(("rel", rs))
        return resolved
    for m in models:
        if isinstance(m, str):
            node_schema = reg.get_node(m)
            if node_schema:
                resolved.append(("node", node_schema))
                continue
            rel_schema = reg.get_relationship(m)
            if rel_schema:
                resolved.append(("rel", rel_schema))
                continue
            raise ValueError(f"Model '{m}' is not registered in SchemaRegistry")
        if isinstance(m, dict):
            if any(
                k in m
                for k in (
                    "type_name",
                    "type_",
                    "type",
                    "source_labels",
                    "target_labels",
                    "from_labels",
                    "to_labels",
                )
            ):
                resolved.append(("rel", m))
            else:
                resolved.append(("node", m))
            continue
        if _is_relationship_model(m):
            resolved.append(("rel", m))
        else:
            resolved.append(("node", m))
    return resolved


def _pgq_ddl_dialect_for_session(session: Any, dialect: str | None) -> str:
    """Resolves the SQL/PGQ DDL dialect used by `create_property_graph`.

    An explicit ``dialect`` wins. Otherwise a DuckDB bridge or a session whose
    dialect is ``duck_pgq`` (or alias ``duckpgq``/``duckdb``) selects the DuckPGQ DDL, and every other
    session keeps the PostgreSQL SQL/PGQ DDL that this method has always emitted.
    """
    if dialect is not None:
        normalized = dialect.strip().lower()
        if normalized in _DUCKDB_DIALECTS:
            return "duckdb"
        if normalized in _PGQ_DIALECTS or not normalized:
            return "postgres"
        return dialect
    session_dialect = (
        (
            ctx.dialect
            if (ctx := resolve_session_context(session)) is not None
            else str(getattr(session, "dialect", "") or getattr(session, "_dialect", ""))
        )
        .strip()
        .lower()
    )
    if session_dialect in _DUCKDB_DIALECTS:
        return "duckdb"
    bridge = getattr(session, "_bridge", None)
    if bridge is not None and type(bridge).__name__ in ("DuckDbBridge", "AsyncDuckDbBridge"):
        return "duckdb"
    return "postgres"


def _validate_duckpgq_graph_name(graph_name: str) -> str:
    """Validates a DuckPGQ property-graph DDL graph name before I/O.

    DuckPGQ property-graph DDL emits the graph name unquoted, so it must be a
    plain 1-63 character ASCII identifier. Non-string values are left to the
    existing native type error.
    """
    if not isinstance(graph_name, str):
        return graph_name
    from voyager_ogm.bridges.base import validate_graph_name

    try:
        return validate_graph_name(graph_name, dialect="duck_pgq")
    except ValueError as exc:
        raise VoyagerInputValueError(
            str(exc),
            code="INVALID_INPUT",
            context={"dialect": "duckdb", "layer": "schema"},
        ) from exc


def _session_ddl_settings(
    session: Any, context: SessionContext | None = None
) -> tuple[str, str | None]:
    """Returns ``(dialect, graph_name)`` from ``context``, ``session.context``, or session attributes."""
    ctx = context if context is not None else resolve_session_context(session)
    if ctx is not None:
        return ctx.dialect, ctx.graph_name
    dialect = getattr(session, "dialect", getattr(session, "_dialect", "cypher"))
    graph = getattr(session, "graph_name", getattr(session, "_graph_name", None))
    return dialect, graph


class SchemaManager:
    """Manages schema constraints, indexes, graph types, and DDL migrations."""

    @staticmethod
    def canonical_vector_index_name(label: str, prop: str, dialect: str = "cypher") -> str:
        """Returns the canonical deterministic vector index name for a given label and property across dialects."""
        return canonical_vector_index_name(label, prop, dialect)

    @staticmethod
    def canonical_fulltext_index_name(
        label_or_type: str,
        properties: list[str] | str,
        dialect: str = "cypher",
    ) -> str:
        """Returns the canonical deterministic full-text index name for a given label/type and properties across dialects."""
        return canonical_fulltext_index_name(label_or_type, properties, dialect)

    @staticmethod
    def generate_cypher_ddl(
        model: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
    ) -> list[str]:
        """Generates openCypher / Neo4j constraint and index creation DDL statements.

        Supports:
        - Unique constraints (REQUIRE n.prop IS UNIQUE)
        - Not Null / Existence constraints (REQUIRE n.prop IS NOT NULL)
        - Property Type Constraints (Neo4j 5.x Graph Types: REQUIRE n.prop :: STRING)
        - Secondary Indexes (FOR (n:Label) ON (n.prop))

        Args:
            model: Target Node or Relationship model class, schema dict, or registered model name.
            include_type_constraints: Whether to emit Neo4j 5.x Enterprise Property Type
                constraints (:: STRING, :: INTEGER). Defaults to False.

        Returns:
            List of executable DDL Cypher statement strings.
        """
        if isinstance(model, str):
            registry = SchemaRegistry.global_registry()
            return registry.generate_cypher_ddl(
                include_type_constraints=include_type_constraints, model_name=model
            )
        if _is_relationship_model(model):
            return emit_cypher_rel_ddl(model, include_type_constraints)
        return emit_cypher_node_ddl(model, include_type_constraints)

    @classmethod
    def generate_drop_ddl(
        cls,
        model: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        dialect: str = "cypher",
    ) -> list[str]:
        """Generates drop statements for constraints and indexes across dialects.

        Args:
            model: Target Node or Relationship model class, schema dict, or registered model name.
            include_type_constraints: Whether to emit drop statements for Property Type constraints.
            dialect: Target dialect ('cypher', 'memgraph', etc.). Defaults to 'cypher'.

        Raises:
            ValueError: If the dialect is unknown.
            NotImplementedError: If the dialect has no per-model DROP DDL emitter.

        Returns:
            List of executable DROP statement strings.
        """
        dialect_norm = dialect.strip().lower()
        if dialect_norm in _MEMGRAPH_DIALECTS:
            return cls.generate_memgraph_drop_ddl(model)
        if dialect_norm in _PGQ_DIALECTS | _DUCKDB_DIALECTS:
            raise NotImplementedError(
                "SchemaManager.generate_drop_ddl() does not generate per-model SQL/PGQ DROP DDL. "
                "Use SchemaManager.generate_pgq_drop_ddl(graph_name) or "
                "SchemaManager.drop_property_graph(session, graph_name) instead."
            )
        if dialect_norm in _GQL_DIALECTS:
            raise NotImplementedError(
                "SchemaManager.generate_drop_ddl() does not generate per-model ISO GQL DROP DDL. "
                "Use SchemaManager.generate_gql_drop_graph_type_ddl(graph_type_name) instead."
            )
        if dialect_norm in _AGE_DIALECTS | _FALKORDB_DIALECTS:
            raise NotImplementedError(
                f"SchemaManager.generate_drop_ddl() does not generate openCypher DROP DDL "
                f"for {dialect.upper()}. Use SchemaManager.generate_drop_index_ddl() or "
                f"SchemaManager.generate_drop_constraint_ddl() with the same dialect."
            )
        if dialect_norm not in _CYPHER_DIALECTS:
            raise VoyagerError(
                f"Unsupported DDL dialect: '{dialect}'. Choose from {_DDL_DIALECT_CHOICES}.",
                code="UNSUPPORTED_DIALECT",
                context={"reason": "unknown_dialect"},
            )
        if isinstance(model, str):
            registry = SchemaRegistry.global_registry()
            return registry.generate_cypher_drop_ddl(
                include_type_constraints=include_type_constraints, model_name=model
            )
        if _is_relationship_model(model):
            return emit_cypher_drop_rel_ddl(model, include_type_constraints)
        return emit_cypher_drop_node_ddl(model, include_type_constraints)

    @classmethod
    def generate_memgraph_ddl(
        cls,
        model: type[Node] | type[Relationship] | dict[str, Any] | str,
    ) -> list[str]:
        """Generates native Memgraph DDL statements (constraints and indexes) for a model.

        Args:
            model: Target Node or Relationship model class, schema dict, or registered model name.

        Returns:
            List of executable Memgraph DDL statement strings.
        """
        if isinstance(model, str):
            registry = SchemaRegistry.global_registry()
            return registry.generate_memgraph_ddl(model_name=model)
        if _is_relationship_model(model):
            return emit_memgraph_rel_ddl(model)
        return emit_memgraph_node_ddl(model)

    @classmethod
    def generate_memgraph_drop_ddl(
        cls,
        model: type[Node] | type[Relationship] | dict[str, Any] | str,
    ) -> list[str]:
        """Generates native Memgraph DROP statements (constraints and indexes) for a model.

        Args:
            model: Target Node or Relationship model class, schema dict, or registered model name.

        Returns:
            List of executable Memgraph DROP statement strings.
        """
        if isinstance(model, str):
            registry = SchemaRegistry.global_registry()
            return registry.generate_memgraph_drop_ddl(model_name=model)
        if _is_relationship_model(model):
            return emit_memgraph_drop_rel_ddl(model)
        return emit_memgraph_drop_node_ddl(model)

    @classmethod
    def _validate_cypher_dialect(
        cls, session: Session, op_name: str, *, context: SessionContext | None = None
    ) -> None:
        """Validates that the session dialect supports openCypher constraint/drop DDL."""
        raw_dialect, _ = _session_ddl_settings(session, context=context)
        dialect = raw_dialect.strip().lower()
        is_drop = "drop" in op_name.lower()
        verb = "DROP CONSTRAINT" if is_drop else "CREATE CONSTRAINT"
        if dialect in _PGQ_DIALECTS | _DUCKDB_DIALECTS:
            action = (
                "drop_property_graph(session, graph_name)"
                if is_drop
                else "create_property_graph(session, graph_name, *models)"
            )
            gen_action = (
                "generate_pgq_drop_ddl(graph_name)"
                if is_drop
                else "generate_pgq_ddl(graph_name, *models)"
            )
            raise NotImplementedError(
                f"SchemaManager.{op_name}() generates openCypher {'DROP' if is_drop else 'constraint'} statements. "
                f"For {dialect.upper()} (SQL:2023 PGQ), use SchemaManager.{action} "
                f"or SchemaManager.{gen_action}."
            )
        if dialect in _AGE_DIALECTS:
            raise NotImplementedError(
                f"Apache AGE does not support Cypher '{verb}' queries. "
                f"Constraints in Apache AGE must be {'dropped' if is_drop else 'defined'} "
                f"on the underlying PostgreSQL relational tables."
            )

    @classmethod
    def generate_ddl(
        cls,
        model: type[Node] | type[Relationship] | dict[str, Any] | str,
        dialect: str = "cypher",
        include_type_constraints: bool = False,
    ) -> list[str]:
        """Generates DDL statements for the specified model and dialect.

        Delegates directly to native voyager-ogm Rust emitters.

        Note on DuckDB:
            DuckDB's property graph extensions implement SQL:2023 PGQ (DuckPGQ), while pure
            relational secondary and vector indexes use DuckDB SQL DDL with the `vss` HNSW extension.

        Args:
            model: Target Node or Relationship model class, schema dict, or model name.
            dialect: Target dialect ('cypher', 'gql', 'pgq', 'duckdb', etc.). Defaults to 'cypher'.
            include_type_constraints: Whether to include Property Type constraints.

        Raises:
            ValueError: If the dialect is unknown.
            NotImplementedError: If the dialect has no full-schema DDL emitter.

        Returns:
            List of executable DDL statement strings.
        """
        dialect_norm = dialect.strip().lower()
        if dialect_norm in _CYPHER_DIALECTS:
            return cls.generate_cypher_ddl(model, include_type_constraints=include_type_constraints)
        if dialect_norm in _MEMGRAPH_DIALECTS:
            return cls.generate_memgraph_ddl(model)
        if dialect_norm in _GQL_DIALECTS:
            if isinstance(model, str):
                reg = SchemaRegistry.global_registry()
                if reg.has_node(model):
                    stmt = reg.generate_gql_alter_node_ddl(model)
                    return [stmt] if stmt else []
                if reg.has_relationship(model):
                    stmt = reg.generate_gql_alter_rel_ddl(model)
                    return [stmt] if stmt else []
                return []
            return [cls.generate_alter_graph_type_ddl(model)]
        if dialect_norm in _PGQ_DIALECTS | _DUCKDB_DIALECTS:
            pgq_dialect = "duckdb" if dialect_norm in _DUCKDB_DIALECTS else "postgres"
            if isinstance(model, str):
                reg = SchemaRegistry.global_registry()
                return [reg.generate_pgq_ddl(model, [model], dialect=pgq_dialect)]
            graph_name = getattr(model, "__name__", "voyager_graph")
            return [cls.generate_pgq_ddl(graph_name, model, dialect=pgq_dialect)]
        if dialect_norm in _AGE_DIALECTS | _FALKORDB_DIALECTS:
            raise NotImplementedError(
                f"SchemaManager.generate_ddl() does not generate full-schema DDL for "
                f"{dialect.upper()}. Use SchemaManager.generate_index_ddl() or "
                f"SchemaManager.generate_constraint_ddl() with the same dialect."
            )
        raise VoyagerError(
            f"Unsupported DDL dialect: '{dialect}'. Choose from {_DDL_DIALECT_CHOICES}.",
            code="UNSUPPORTED_DIALECT",
            context={"reason": "unknown_dialect"},
        )

    @classmethod
    def generate_index_ddl(
        cls,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        dialect: str = "cypher",
        graph_name: str | None = None,
    ) -> list[str]:
        """Generates CREATE INDEX DDL statements without executing them.

        Supports multi-dialect generation via native Rust emitters:
        - 'cypher': openCypher / Neo4j 5+ index syntax
        - 'memgraph': Memgraph vector index and openCypher index syntax
        - 'duckdb': DuckDB vss HNSW vector index and relational SQL index syntax
        - 'postgres' / 'pgq': standard SQL relational index syntax
        - 'falkordb': FalkorDB Cypher index syntax
        - 'age': Apache AGE relational index syntax (targets graph schema)

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            dialect: Target dialect ('cypher', 'memgraph', 'duckdb', 'postgres', 'falkordb', 'age', 'pgq'). Defaults to 'cypher'.
            graph_name: Optional Apache AGE graph schema target (defaults to session / DEFAULT_AGE_GRAPH).

        Returns:
            List of executable CREATE INDEX statement strings.
        """
        stmts: list[str] = []
        for kind, spec in _resolve_model_specs(*models):
            if kind == "node":
                stmts.extend(emit_node_index_ddl(spec, dialect, graph_name=graph_name))
            else:
                stmts.extend(emit_rel_index_ddl(spec, dialect, graph_name=graph_name))
        return stmts

    @classmethod
    def generate_constraint_ddl(
        cls,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        dialect: str = "cypher",
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Generates CREATE CONSTRAINT DDL statements without executing them.

        Supports multi-dialect generation via native Rust emitters:
        - 'cypher': openCypher / Neo4j UNIQUE, NOT NULL, and Property Type constraints
        - 'memgraph': Memgraph UNIQUE and EXISTS constraints
        - 'falkordb': FalkorDB supporting range indexes and GRAPH.CONSTRAINT CREATE commands
        - 'postgres' / 'duckdb' / 'pgq': standard SQL UNIQUE table constraints

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            dialect: Target dialect ('cypher', 'memgraph', 'falkordb', 'postgres', etc.). Defaults to 'cypher'.
            include_type_constraints: Whether to include Property Type constraints (:: STRING).
            graph_name: Optional target graph name (used for FalkorDB and Apache AGE).

        Returns:
            List of executable CREATE CONSTRAINT statement strings.
        """
        stmts: list[str] = []
        for kind, spec in _resolve_model_specs(*models):
            if kind == "node":
                stmts.extend(
                    emit_node_constraint_ddl(
                        spec, dialect, include_type_constraints, graph_name=graph_name
                    )
                )
            else:
                stmts.extend(
                    emit_rel_constraint_ddl(
                        spec, dialect, include_type_constraints, graph_name=graph_name
                    )
                )
        return stmts

    @classmethod
    def generate_drop_index_ddl(
        cls,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        dialect: str = "cypher",
        graph_name: str | None = None,
    ) -> list[str]:
        """Generates DROP INDEX DDL statements without executing them.

        Supports multi-dialect generation via native Rust emitters.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            dialect: Target dialect ('cypher', 'postgres', 'falkordb', etc.). Defaults to 'cypher'.
            graph_name: Optional Apache AGE graph schema target.

        Returns:
            List of executable DROP INDEX statement strings.
        """
        stmts: list[str] = []
        for kind, spec in _resolve_model_specs(*models):
            if kind == "node":
                stmts.extend(emit_node_drop_index_ddl(spec, dialect, graph_name=graph_name))
            else:
                stmts.extend(emit_rel_drop_index_ddl(spec, dialect, graph_name=graph_name))
        return stmts

    @classmethod
    def generate_drop_constraint_ddl(
        cls,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        dialect: str = "cypher",
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]:
        """Generates DROP CONSTRAINT DDL statements without executing them.

        Supports multi-dialect generation via native Rust emitters.

        Args:
            *models: Node and Relationship model classes, schema dicts, or registered model names.
            dialect: Target dialect ('cypher', 'postgres', etc.). Defaults to 'cypher'.
            include_type_constraints: Whether to include Property Type constraints.
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executable DROP CONSTRAINT statement strings.
        """
        stmts: list[str] = []
        for kind, spec in _resolve_model_specs(*models):
            if kind == "node":
                stmts.extend(
                    emit_node_drop_constraint_ddl(
                        spec, dialect, include_type_constraints, graph_name=graph_name
                    )
                )
            else:
                stmts.extend(
                    emit_rel_drop_constraint_ddl(
                        spec, dialect, include_type_constraints, graph_name=graph_name
                    )
                )
        return stmts

    @classmethod
    def create_constraints(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Applies only CONSTRAINT statements to the database session.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        If a statement fails because it requires Neo4j Enterprise Edition (for
        example an existence constraint on Neo4j Community), it is recorded and the
        remaining statements still run; after the loop one `VoyagerError`
        (`SCHEMA_ERROR`) lists every skipped statement. Any other error is re-raised
        immediately.

        Args:
            session: Active Voyager database session.
            *models: Model classes, schema dicts, or model names.
            include_type_constraints: Whether to include Property Type constraints.
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed constraint queries.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        if hasattr(session, "create_constraints"):
            return session.create_constraints(
                *models,
                include_type_constraints=include_type_constraints,
                graph_name=graph_name,
            )
        dialect, ctx_graph = _session_ddl_settings(session, context=context)
        target_graph = graph_name if graph_name is not None else ctx_graph
        statements = cls.generate_constraint_ddl(
            *models,
            dialect=dialect,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
        )
        applied: list[str] = []
        skipped: list[str] = []
        first_err: BaseException | None = None
        for stmt in statements:
            try:
                session.execute(stmt)
            except Exception as exc:
                if _is_enterprise_only_constraint_error(exc):
                    if first_err is None:
                        first_err = exc
                    skipped.append(stmt)
                    continue
                if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        if skipped and first_err is not None:
            _raise_enterprise_constraint_error(skipped, first_err)
        return applied

    @classmethod
    def create_indexes(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        graph_name: str | None = None,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Applies only INDEX creation statements to the database session.

        Args:
            session: Active Voyager database session.
            *models: Model classes, schema dicts, or model names.
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed index queries.
        """
        if hasattr(session, "create_indexes"):
            return session.create_indexes(*models, graph_name=graph_name)
        dialect, ctx_graph = _session_ddl_settings(session, context=context)
        target_graph = graph_name if graph_name is not None else ctx_graph
        applied = cls.generate_index_ddl(*models, dialect=dialect, graph_name=target_graph)
        for stmt in applied:
            try:
                session.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                    continue
                raise
        return applied

    @classmethod
    def drop_constraints(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Drops only the generated CONSTRAINT statements from the database session.

        Constraint names are the deterministic names Voyager generates for the
        models; constraints created under other names are not listed from the
        catalog and are left in place.

        Args:
            session: Active Voyager database session.
            *models: Model classes, schema dicts, or model names.
            include_type_constraints: Whether to drop Property Type constraints.
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed drop constraint queries.
        """
        if hasattr(session, "drop_constraints"):
            return session.drop_constraints(
                *models,
                include_type_constraints=include_type_constraints,
                graph_name=graph_name,
            )
        dialect, ctx_graph = _session_ddl_settings(session, context=context)
        target_graph = graph_name if graph_name is not None else ctx_graph
        dropped = cls.generate_drop_constraint_ddl(
            *models,
            dialect=dialect,
            include_type_constraints=include_type_constraints,
            graph_name=target_graph,
        )
        for stmt in dropped:
            try:
                session.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=True):
                    continue
                raise
        return dropped

    @classmethod
    def drop_indexes(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        graph_name: str | None = None,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Drops only INDEX statements from the database session.

        Args:
            session: Active Voyager database session.
            *models: Model classes, schema dicts, or model names.
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed drop index queries.
        """
        if hasattr(session, "drop_indexes"):
            return session.drop_indexes(*models, graph_name=graph_name)
        dialect, ctx_graph = _session_ddl_settings(session, context=context)
        target_graph = graph_name if graph_name is not None else ctx_graph
        dropped = cls.generate_drop_index_ddl(*models, dialect=dialect, graph_name=target_graph)
        for stmt in dropped:
            try:
                session.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=True):
                    continue
                raise
        return dropped

    @classmethod
    def apply_schema(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Applies declarative constraints and indexes (including vector indexes) to the session.

        If no models are provided, discovers and applies schema for all models registered
        in the global SchemaRegistry.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        Constraints that require Neo4j Enterprise Edition (for example existence
        constraints on Neo4j Community) are recorded while the remaining constraints
        and indexes are still applied; one `VoyagerError` (`SCHEMA_ERROR`) then lists
        every skipped statement. Any other error is re-raised immediately.

        Args:
            session: Active database session.
            *models: Optional Node and Relationship model classes, schema dicts, or model names.
            include_type_constraints: Whether to include Property Type constraints (e.g. :: STRING).
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed DDL query statement strings.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        dialect, ctx_graph = _session_ddl_settings(session, context=context)
        target_graph = graph_name if graph_name is not None else ctx_graph
        applied: list[str] = []
        skipped: list[str] = []
        first_err: BaseException | None = None
        try:
            c_stmts = cls.generate_constraint_ddl(
                *models,
                dialect=dialect,
                include_type_constraints=include_type_constraints,
                graph_name=target_graph,
            )
            for stmt in c_stmts:
                try:
                    session.execute(stmt)
                except Exception as exc:
                    if _is_enterprise_only_constraint_error(exc):
                        if first_err is None:
                            first_err = exc
                        skipped.append(stmt)
                        continue
                    if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                        continue
                    raise
                applied.append(stmt)
        except NotImplementedError:
            pass

        i_stmts = cls.generate_index_ddl(*models, dialect=dialect, graph_name=target_graph)
        for stmt in i_stmts:
            try:
                session.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        if skipped and first_err is not None:
            _raise_enterprise_constraint_error(skipped, first_err)
        return applied

    @classmethod
    async def apply_schema_async(
        cls,
        session: Any,
        *models: type[Node] | type[Relationship] | dict[str, Any] | str,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Asynchronously applies declarative constraints and indexes (including vector indexes) to the session.

        If no models are provided, discovers and applies schema for all models registered
        in the global SchemaRegistry.

        Uniqueness constraints are emitted before existence (NOT NULL) constraints.
        Constraints that require Neo4j Enterprise Edition (for example existence
        constraints on Neo4j Community) are recorded while the remaining constraints
        and indexes are still applied; one `VoyagerError` (`SCHEMA_ERROR`) then lists
        every skipped statement. Any other error is re-raised immediately.

        Args:
            session: Active asynchronous database session.
            *models: Optional Node and Relationship model classes, schema dicts, or model names.
            include_type_constraints: Whether to include Property Type constraints (e.g. :: STRING).
            graph_name: Optional Apache AGE graph schema target.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed DDL query statement strings.

        Raises:
            VoyagerError: If one or more constraints require Neo4j Enterprise Edition.
        """
        dialect, ctx_graph = _session_ddl_settings(session, context=context)
        target_graph = graph_name if graph_name is not None else ctx_graph
        applied: list[str] = []
        skipped: list[str] = []
        first_err: BaseException | None = None
        try:
            c_stmts = cls.generate_constraint_ddl(
                *models,
                dialect=dialect,
                include_type_constraints=include_type_constraints,
                graph_name=target_graph,
            )
            for stmt in c_stmts:
                try:
                    await session.execute(stmt)
                except Exception as exc:
                    if _is_enterprise_only_constraint_error(exc):
                        if first_err is None:
                            first_err = exc
                        skipped.append(stmt)
                        continue
                    if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                        continue
                    raise
                applied.append(stmt)
        except NotImplementedError:
            pass

        i_stmts = cls.generate_index_ddl(*models, dialect=dialect, graph_name=target_graph)
        for stmt in i_stmts:
            try:
                await session.execute(stmt)
            except Exception as exc:
                if _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                    continue
                raise
            applied.append(stmt)
        if skipped and first_err is not None:
            _raise_enterprise_constraint_error(skipped, first_err)
        return applied

    @classmethod
    def create_all(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship],
        include_type_constraints: bool = False,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Applies all generated DDL constraint statements to the database session.

        Args:
            session: Active Voyager database session.
            *models: Model classes to generate and apply constraints for.
            include_type_constraints: Whether to include Property Type constraints.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed DDL queries.

        Raises:
            NotImplementedError: If the session dialect does not support openCypher constraint DDL.
        """
        ctx = context if context is not None else resolve_session_context(session)
        dialect, target_graph = _session_ddl_settings(session, context=ctx)
        if dialect.strip().lower() in _FALKORDB_DIALECTS:
            if not models:
                return []
            return cls.apply_schema(
                session,
                *models,
                include_type_constraints=include_type_constraints,
                graph_name=target_graph,
                context=ctx,
            )
        cls._validate_cypher_dialect(session, "create_all", context=ctx)
        applied: list[str] = []
        for model in models:
            for stmt in cls.generate_ddl(
                model, dialect=dialect, include_type_constraints=include_type_constraints
            ):
                try:
                    session.execute(stmt)
                    applied.append(stmt)
                except Exception as exc:
                    if not _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=False):
                        raise
        return applied

    @classmethod
    def drop_all(
        cls,
        session: Session,
        *models: type[Node] | type[Relationship],
        include_type_constraints: bool = False,
        context: SessionContext | None = None,
    ) -> list[str]:
        """Drops the generated constraints and indexes for the specified models.

        The dropped names are the deterministic names produced by Voyager
        (``constraint_<label>_<prop>_<kind>``, ``uq_<table>_<prop>`` and the
        matching index names). Catalog objects created under other names are
        intentionally left in place.

        Args:
            session: Active Voyager database session.
            *models: Model classes to drop constraints for.
            include_type_constraints: Whether to drop Property Type constraints.
            context: Optional ``SessionContext`` carrying dialect and graph defaults.

        Returns:
            List of executed DROP queries.

        Raises:
            NotImplementedError: If the session dialect does not support openCypher DROP constraint DDL.
        """
        check = getattr(session, "_check_destructive_operation", None)
        if callable(check):
            check("schema drop")
        ctx = context if context is not None else resolve_session_context(session)
        dialect, target_graph = _session_ddl_settings(session, context=ctx)
        if dialect.strip().lower() in _FALKORDB_DIALECTS:
            if not models:
                return []
            falkor_dropped = cls.drop_constraints(
                session,
                *models,
                include_type_constraints=include_type_constraints,
                graph_name=target_graph,
                context=ctx,
            )
            falkor_dropped.extend(
                cls.drop_indexes(session, *models, graph_name=target_graph, context=ctx)
            )
            return falkor_dropped
        cls._validate_cypher_dialect(session, "drop_all", context=ctx)
        dropped: list[str] = []
        for model in models:
            for stmt in cls.generate_drop_ddl(
                model, include_type_constraints=include_type_constraints, dialect=dialect
            ):
                try:
                    session.execute(stmt)
                    dropped.append(stmt)
                except Exception as exc:
                    if not _is_idempotent_ddl_error(exc, dialect=dialect, is_drop=True):
                        raise
        return dropped

    @classmethod
    def create_property_graph(
        cls,
        session: Session,
        graph_name: str,
        *models: type[Node] | type[Relationship],
        dialect: str | None = None,
    ) -> str:
        """Applies SQL:2023 PGQ `CREATE PROPERTY GRAPH` DDL to the active session.

        The DDL dialect follows the session: an embedded DuckDB bridge or a
        `duck_pgq` (or alias `duckpgq` / `duckdb`) session emits the DuckPGQ form (which omits the
        PostgreSQL `KEY` and `PROPERTIES` clauses), and every other session emits
        the PostgreSQL form. Pass ``dialect="duck_pgq"`` (or ``"duckdb"``) or ``dialect="postgres"``
        to choose explicitly. DuckPGQ graph names must be plain 1-63 character
        ASCII identifiers and raise `INVALID_INPUT` before any I/O otherwise.

        Args:
            session: Active database session (DuckPGQ, or PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)).
            graph_name: Identifier name for the property graph.
            *models: Model classes to register.
            dialect: Optional SQL/PGQ DDL dialect override (`"duckdb"` or
                `"postgres"`). Defaults to the session's dialect, preserving the
                previous PostgreSQL behaviour when no DuckDB session is detected.

        Returns:
            The executed DDL statement.
        """
        resolved_dialect = _pgq_ddl_dialect_for_session(session, dialect)
        if resolved_dialect.strip().lower() in _DUCKDB_DIALECTS:
            _validate_duckpgq_graph_name(graph_name)
        ddl = cls.generate_pgq_ddl(graph_name, *models, dialect=resolved_dialect)
        session.execute(ddl)
        return ddl

    @classmethod
    def drop_property_graph(
        cls,
        session: Session,
        graph_name: str,
    ) -> str:
        """Drops a SQL:2023 PGQ property graph from the active session.

        Args:
            session: Active database session.
            graph_name: Identifier name of property graph to drop.

        Returns:
            The executed DROP statement.
        """
        resolved_dialect = _pgq_ddl_dialect_for_session(session, None)
        if resolved_dialect.strip().lower() in _DUCKDB_DIALECTS:
            _validate_duckpgq_graph_name(graph_name)
        check = getattr(session, "_check_destructive_operation", None)
        if callable(check):
            check("DROP PROPERTY GRAPH")
        ddl = cls.generate_pgq_drop_ddl(graph_name, dialect=resolved_dialect)
        session.execute(ddl)
        return ddl

    @staticmethod
    def generate_alter_graph_type_ddl(
        model: type[Node] | type[Relationship] | dict[str, Any],
        source_node: type[Node] | str | None = None,
        target_node: type[Node] | str | None = None,
    ) -> str:
        """[Experimental] Generates Cypher 25 / ISO GQL `ALTER CURRENT GRAPH TYPE ADD ...` DDL statement.

        Note: Cypher 25 Graph Types are an experimental draft feature currently
        previewed in Neo4j 5.26+.

        Supports:
        - `ALTER CURRENT GRAPH TYPE ADD NODE TYPE (:Label {prop :: TYPE, ...})`
        - `ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE (:Source)-[:TYPE {prop :: TYPE}]->(:Target)`

        Args:
            model: Target Node or Relationship model class.
            source_node: Source Node class or label string (for Relationship types).
            target_node: Target Node class or label string (for Relationship types).

        Returns:
            Executable `ALTER CURRENT GRAPH TYPE` DDL string.
        """
        if _is_relationship_model(model):
            src_str = getattr(source_node, "__name__", str(source_node)) if source_node else None
            tgt_str = getattr(target_node, "__name__", str(target_node)) if target_node else None
            return emit_gql_alter_rel_ddl(model, src_str, tgt_str)
        return emit_gql_alter_node_ddl(model)

    @classmethod
    def generate_cypher25_graph_type_ddl(
        cls,
        *models: type[Node] | type[Relationship] | dict[str, Any],
    ) -> str:
        """Generates Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` DDL statement.

        Emits declarative open graph type schema blocks enforcing node element types,
        relationship element types, implied labels, property types, keys (IS KEY),
        uniqueness (IS UNIQUE), and existence (NOT NULL).

        Args:
            *models: Node and Relationship model classes to include in the graph type.

        Returns:
            Executable Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` statement.
        """
        nodes, rels = _split_models(models)
        return emit_cypher25_graph_type_ddl(nodes, rels)

    @staticmethod
    def generate_cypher25_drop_graph_type_ddl() -> str:
        """Emits Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET {}` statement to reset the graph type."""
        return emit_cypher25_drop_graph_type_ddl()

    @classmethod
    def generate_gql_graph_type_ddl(
        cls,
        graph_type_name: str,
        *models: type[Node] | type[Relationship] | dict[str, Any],
    ) -> str:
        """Generates standard ISO GQL `CREATE GRAPH TYPE <name> AS { ... }` definition.

        Args:
            graph_type_name: Identifier name for the Graph Type.
            *models: Node and Relationship model classes to include in the schema.

        Returns:
            Executable ISO GQL `CREATE GRAPH TYPE` statement.
        """
        nodes, rels = _split_models(models)
        return emit_gql_graph_type_ddl(graph_type_name, nodes, rels)

    @staticmethod
    def generate_gql_drop_graph_type_ddl(graph_type_name: str) -> str:
        """Emits an ISO GQL `DROP GRAPH TYPE` DDL statement.

        Args:
            graph_type_name: Identifier name for the Graph Type to drop.

        Returns:
            Executable ISO GQL `DROP GRAPH TYPE` statement.
        """
        return emit_gql_drop_graph_type_ddl(graph_type_name)

    @classmethod
    def generate_pgq_ddl(
        cls,
        graph_name: str,
        *models: type[Node] | type[Relationship] | dict[str, Any],
        dialect: str = "postgres",
    ) -> str:
        """Generates standard SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` statement.

        Args:
            graph_name: Identifier name for the Property Graph.
            *models: Node and Relationship model classes to include.
            dialect: Target dialect ('postgres' or 'duckdb'). Defaults to 'postgres'.

        Returns:
            Executable `CREATE PROPERTY GRAPH` statement.

        Raises:
            VoyagerInputValueError: With `INVALID_INPUT` when a DuckDB/DuckPGQ
                graph name is not a plain 1-63 character ASCII identifier.
        """
        if dialect.strip().lower() in _DUCKDB_DIALECTS:
            _validate_duckpgq_graph_name(graph_name)
        if not models:
            return SchemaRegistry.global_registry().generate_pgq_ddl(graph_name, dialect=dialect)
        nodes, rels = _split_models(models)
        _add_pgq_endpoint_nodes(nodes, rels)
        return emit_pgq_property_graph_ddl(graph_name, nodes, rels, dialect=dialect)

    @classmethod
    def generate_table_ddl(
        cls,
        *models: type[Node] | type[Relationship] | dict[str, Any],
        dialect: str = "postgres",
    ) -> list[str]:
        """Generates standard relational table DDL (CREATE TABLE IF NOT EXISTS) for SQL/PGQ.

        Emits vertex tables first, followed by edge tables with foreign-key references
        to endpoint node tables and surrogate primary keys (or declared primary keys) to
        support parallel edges. For DuckDB, required sequences are emitted before edge tables.

        Args:
            *models: Node and Relationship model classes or schema dicts.
            dialect: Target SQL dialect ('postgres' or 'duckdb'). Defaults to 'postgres'.

        Returns:
            List of executable DDL statement strings.
        """
        if not models:
            return SchemaRegistry.global_registry().generate_table_ddl(dialect=dialect)
        nodes, rels = _split_models(models)
        _add_pgq_endpoint_nodes(nodes, rels)
        return emit_table_ddl(nodes, rels, dialect=dialect)

    @classmethod
    def generate_pgq_schema_ddl(
        cls,
        graph_name: str,
        *models: type[Node] | type[Relationship] | dict[str, Any],
        dialect: str = "postgres",
    ) -> list[str]:
        """Generates complete SQL/PGQ schema DDL in executable run order.

        Returns tables, constraints, secondary indexes, and CREATE PROPERTY GRAPH
        statements in the exact sequence required for single-pass migration execution.

        Args:
            graph_name: Identifier name for the Property Graph.
            *models: Node and Relationship model classes or schema dicts.
            dialect: Target SQL dialect ('postgres' or 'duckdb'). Defaults to 'postgres'.

        Returns:
            List of executable DDL statement strings in run order.
        """
        if dialect.strip().lower() in _DUCKDB_DIALECTS:
            _validate_duckpgq_graph_name(graph_name)
        if not models:
            return SchemaRegistry.global_registry().generate_pgq_schema_ddl(
                graph_name, dialect=dialect
            )
        nodes, rels = _split_models(models)
        _add_pgq_endpoint_nodes(nodes, rels)
        return emit_pgq_schema_ddl(graph_name, nodes, rels, dialect=dialect)

    @staticmethod
    def generate_pgq_drop_ddl(graph_name: str, dialect: str = "postgres") -> str:
        """Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` DDL statement.

        Args:
            graph_name: Identifier name for the Property Graph to drop.
            dialect: Target dialect (`postgres` by default, or a DuckDB/DuckPGQ
                alias to apply the DuckPGQ graph-name rule).

        Returns:
            Executable `DROP PROPERTY GRAPH` statement.
        """
        if dialect.strip().lower() in _DUCKDB_DIALECTS:
            _validate_duckpgq_graph_name(graph_name)
        return emit_pgq_drop_property_graph_ddl(graph_name, dialect=dialect)
