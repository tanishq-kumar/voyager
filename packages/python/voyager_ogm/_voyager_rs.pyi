"""Type stubs for the native Rust PyO3 extension module `_voyager_rs`."""

from __future__ import annotations

from collections.abc import Collection, Mapping, Sequence
from typing import Any, Literal, NotRequired, TypedDict

QUERY_SPEC_VERSION: int
QUERY_SPEC_REVISION: int

VOYAGER_META_TYPE: str
VOYAGER_META_ENCODING: str
VOYAGER_META_KIND: str
ARROW_EXTENSION_NAME: str
ARROW_UUID_EXTENSION: str
META_TYPE_DATE: str
META_TYPE_TIME: str
META_TYPE_TIME_TZ: str
META_TYPE_LOCAL_DATETIME: str
META_TYPE_DATETIME_TZ: str
META_TYPE_DURATION: str
META_TYPE_DECIMAL: str
META_TYPE_UUID: str
META_TYPE_HUGEINT: str
META_TYPE_POINT: str
META_TYPE_JSON: str
META_ENCODING_JSON: str
META_KIND_NODE: str
META_KIND_RELATIONSHIP: str
META_KIND_PATH: str

class _SelectInLoadSpec(TypedDict):
    """Specification passed to ``NativeQueryBuilder.selectin_relationship``."""

    source_variable: str
    source_labels: Sequence[str]
    source_key: str
    source_key_alias: str
    keys_param: str
    rel_type: str
    direction: Literal[
        "outgoing",
        "incoming",
        "undirected",
        "out",
        "in",
        "both",
        "->",
        "<-",
        "-",
        "--",
    ]
    rel_variable: str
    target_variable: str
    target_labels: Sequence[str]
    target_columns: Sequence[tuple[str, str]]
    edge_columns: NotRequired[Sequence[tuple[str, str]] | None]
    target_element_id_alias: NotRequired[str | None]
    target_labels_alias: NotRequired[str | None]
    edge_element_id_alias: NotRequired[str | None]

class NativeQueryBuilder:
    """Native Rust Query Builder arena wrapper."""

    def __init__(self) -> None: ...
    def match(self) -> None: ...
    def optional_match(self) -> None: ...
    def node(
        self,
        variable: str | None = None,
        labels: list[str] | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def node_label_expr(
        self,
        expr: Mapping[str, object],
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def to(
        self,
        edge_types: list[str] | None = None,
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def out_label_expr(
        self,
        expr: Mapping[str, object],
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def from_edge(
        self,
        edge_types: list[str] | None = None,
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def in_label_expr(
        self,
        expr: Mapping[str, object],
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def edge(
        self,
        edge_types: list[str] | None = None,
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def edge_label_expr(
        self,
        expr: Mapping[str, object],
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def hops(self, min: int | None = None, max: int | None = None) -> None: ...
    def trail(self, variable: str | None = None) -> None: ...
    def simple(self, variable: str | None = None) -> None: ...
    def acyclic(self, variable: str | None = None) -> None: ...
    def walk(self, variable: str | None = None) -> None: ...
    def path_variable(self, variable: str) -> None: ...
    def path_mode(self, mode: str) -> None: ...
    def get_path_mode(self) -> str | None: ...
    def where_property(self, var: str, prop: str, op: str, val: Any) -> None: ...
    def where_eq(self, var: str, prop: str, val: Any) -> None: ...
    def where_ne(self, var: str, prop: str, val: Any) -> None: ...
    def where_gt(self, var: str, prop: str, val: Any) -> None: ...
    def where_gte(self, var: str, prop: str, val: Any) -> None: ...
    def where_lt(self, var: str, prop: str, val: Any) -> None: ...
    def where_lte(self, var: str, prop: str, val: Any) -> None: ...
    def where_in(self, var: str, prop: str, val: Any) -> None: ...
    def where_not_in(self, var: str, prop: str, val: Any) -> None: ...
    def where_contains(self, var: str, prop: str, val: str) -> None: ...
    def where_starts_with(self, var: str, prop: str, val: str) -> None: ...
    def where_ends_with(self, var: str, prop: str, val: str) -> None: ...
    def return_(self) -> None: ...
    def with_(self) -> None: ...
    def create(self) -> None: ...
    def merge(self) -> None: ...
    def create_relationship(
        self,
        source: str,
        rel_type: str,
        target: str,
        direction: str = ...,
        variable: str | None = None,
        properties: list[tuple[str, Any]] | None = None,
    ) -> None: ...
    def merge_relationship(
        self,
        source: str,
        rel_type: str,
        target: str,
        direction: str = ...,
        variable: str | None = None,
        properties: tuple[list[tuple[str, Any]], list[tuple[str, Any]], list[tuple[str, Any]]]
        | None = None,
    ) -> None: ...
    def navigate_relationship(self, spec: dict[str, Any]) -> None: ...
    def connect_relationship(self, spec: dict[str, Any]) -> None: ...
    def disconnect_relationship(self, spec: dict[str, Any]) -> None: ...
    def relationship_batch(self, spec: dict[str, Any]) -> None: ...
    def selectin_relationship(self, spec: _SelectInLoadSpec) -> None: ...
    def on_create_set(self, var: str, prop: str, val: Any) -> None: ...
    def on_match_set(self, var: str, prop: str, val: Any) -> None: ...
    def on_create_and_match_set(self, var: str, prop: str, val: Any) -> None: ...
    def fold_merge_eq(self, variable: str, property: str, value: Any) -> None: ...
    def set_property(self, var: str, prop: str, val: Any) -> None: ...
    def set_merge(self, var: str, val: Any) -> None: ...
    def delete(self, targets: list[str]) -> None: ...
    def detach_delete(self, targets: list[str]) -> None: ...
    def unwind(self, param_name: str, alias: str) -> None: ...
    def union(self, other: NativeQueryBuilder) -> None: ...
    def union_all(self, other: NativeQueryBuilder) -> None: ...
    def has_union(self) -> bool: ...
    def load_csv(self, url: str, with_headers: bool = True, alias: str = "row") -> None: ...
    def remove_property(self, var: str, prop: str) -> None: ...
    def field(self, var: str, prop: str, alias: str | None = None) -> None: ...
    def aggregate(self, var: str, prop: str, func: str, alias: str | None = None) -> None: ...
    def aggregate_expr(self, expr: Any, func: str, alias: str | None = None) -> None: ...
    def order_by(self, var: str, prop: str, ascending: bool) -> None: ...
    def has_mutations(self) -> bool: ...
    def has_destructive_mutations(self) -> bool: ...
    def first_mutation_clause(self) -> str | None: ...
    def first_destructive_clause(self) -> str | None: ...
    def import_match_patterns(
        self, other: NativeQueryBuilder, seen_vars: list[str] | None = None
    ) -> list[str]: ...
    def pattern(self) -> None: ...
    def where_expr(self, expr: Any) -> None: ...
    def select_expr(self, expr: Any, alias: str | None = None) -> None: ...
    def custom_expr(self, expr: Any, alias: str | None = None) -> None: ...
    def wildcard(self) -> None: ...
    def order_by_expr(self, expr: Any, ascending: bool) -> None: ...
    def distinct(self) -> None: ...
    def limit(self, limit: int) -> None: ...
    def limit_param(self, name: str) -> None: ...
    def skip(self, skip: int) -> None: ...
    def skip_param(self, name: str) -> None: ...
    def offset(self, offset: int) -> None: ...
    def offset_param(self, name: str) -> None: ...
    def let_(self, variable: str, expr: Any) -> None: ...
    def filter_(self, predicate: Any) -> None: ...
    def linear_filter(self, predicate: Any) -> None: ...
    def call_procedure(
        self,
        procedure_name: str,
        args: list[object] | tuple[object, ...] = ...,
        kwargs: dict[str, object] | None = None,
    ) -> None: ...
    def yield_items(self, items: list[str]) -> None: ...
    def call_subquery(
        self,
        subquery: object,
        import_vars: Sequence[str] = ...,
        in_transactions: bool = False,
        batch_size: int | None = None,
    ) -> None: ...
    def fulltext_search(
        self,
        dialect: str,
        is_relationship: bool,
        target_name: str,
        falkordb_target: str,
        query_string: str,
        properties: list[str] = ...,
        yield_node: str = "node",
        yield_score: str = "score",
    ) -> None: ...
    def explain(self) -> None: ...
    def profile(self) -> None: ...
    def execution_mode(self) -> str: ...
    def clause_mode(self) -> str | None: ...
    def last_merged_variable(self) -> str | None: ...
    def is_variable_declared(self, var: str) -> bool: ...
    def find_variables_by_labels(self, labels: list[str]) -> list[str]: ...
    def clone_builder(self) -> NativeQueryBuilder: ...
    def __copy__(self) -> NativeQueryBuilder: ...
    def __deepcopy__(self, _memo: Any) -> NativeQueryBuilder: ...
    def to_spec_dict(self) -> dict[str, Any]: ...
    def compile(
        self,
        dialect: str = "cypher",
        graph_name: str | None = None,
        optimize: bool = True,
        optimization_level: str = "standard",
        engine: str | None = None,
        engine_version: str | None = None,
    ) -> dict[str, Any]:
        """Compiles this builder and returns ``statement`` and ``parameters``.

        ``engine`` optionally names a target engine profile (for example
        ``"memgraph"`` or ``"falkordb"``) for engine-specific compile guards;
        ``engine_version`` supplies the server version for version-gated guards
        (FalkorDB fixed releases are 4.22.6 or later on the 4.x line and 6.x
        releases in 6.0.0 <= v < 7.0.0; 5.x, 7.x or later, missing and
        unparseable versions fail closed). Leaving them ``None`` emits the same
        text as before.

        The ``statement`` text keeps the target dialect's own placeholder style:
        Apache AGE text carries one outer ``%s`` for the agtype parameter map and
        leaves a literal ``%`` as a single ``%``, while SQL/PGQ text keeps
        ``$name`` placeholders. Wrap the returned values in ``CompiledQuery`` (or
        compile a ``Query``) to call ``CompiledQuery.for_psycopg()``, which, when
        parameters are bound, doubles the literal ``%`` and rewrites the
        placeholders for a raw psycopg cursor; with no parameters it returns the
        text unchanged and ``None``.
        """
        ...
    def engine_guard_refuses(
        self,
        dialect: str = "cypher",
        graph_name: str | None = None,
        optimize: bool = True,
        optimization_level: str = "standard",
        engine: str | None = None,
        engine_version: str | None = None,
    ) -> bool:
        """Reports whether an engine guard would refuse this builder before compiling.

        Uses the same dialect, optimization settings, engine name and engine
        version as ``compile`` but emits no statement text and no Python
        warnings.
        """
        ...
    def extract_topology(self) -> dict[str, Any]: ...
    def validate(self, registry: NativeSchemaRegistry | None = None) -> dict[str, Any]: ...

class NativeUnitOfWorkScope:
    """Native in-memory Unit of Work scope with dirty arena state rollback."""

    def __init__(self, id: int) -> None: ...
    @property
    def id(self) -> int: ...
    @property
    def state(self) -> str: ...
    @property
    def is_active(self) -> bool: ...
    def commit(self) -> None: ...
    def rollback(self) -> None: ...
    def savepoint(self, name: str) -> None: ...
    def rollback_to_savepoint(self, name: str) -> None: ...
    def release_savepoint(self, name: str) -> None: ...

class NativeUnitOfWork:
    """Native In-Memory Unit of Work for dirty entity state management."""

    def __init__(self) -> None: ...
    @property
    def len(self) -> int: ...
    @property
    def is_empty(self) -> bool: ...
    def clear(self) -> None: ...

class ModelBinding:
    """A model selected by resolving a graph element's label set against declared signatures."""

    model_id: str | None
    name: str
    labels: list[str]
    primary_key: str | None
    def storage_label(self) -> str | None: ...

class NativeSchemaRegistry:
    """Centralized, thread-safe Native Schema Registry for graph models and property metadata."""

    def __init__(self) -> None: ...
    @staticmethod
    def global_registry() -> NativeSchemaRegistry: ...
    @staticmethod
    def global_() -> NativeSchemaRegistry: ...
    def register_node(
        self,
        name: str,
        labels: list[str],
        fields: dict[str, Any] | list[dict[str, Any]],
        primary_key: str | None = None,
        fulltext_indexes: list[Any] | None = None,
        description: str | None = None,
    ) -> None: ...
    def register_node_with_identity(
        self,
        model_id: str,
        name: str,
        labels: list[str],
        fields: dict[str, Any] | list[dict[str, Any]],
        fulltext_indexes: list[Any] | None = None,
        description: str | None = None,
    ) -> None: ...
    def register_relationship_declarations(
        self,
        model_name_or_id: str,
        declarations: list[dict[str, Any]],
    ) -> None: ...
    def register_node_schema(self, schema: dict[str, Any]) -> None: ...
    def register_relationship(
        self,
        name: str,
        type_name: str,
        source_labels: list[str] | None = None,
        target_labels: list[str] | None = None,
        fields: dict[str, Any] | list[dict[str, Any]] | None = None,
        directed: bool = True,
        fulltext_indexes: list[Any] | None = None,
        model_id: str | None = None,
        description: str | None = None,
    ) -> None: ...
    def register_relationship_schema(self, schema: dict[str, Any]) -> None: ...
    def primary_key_for(self, model_id: str) -> str | None: ...
    def merge_key_for(
        self, model_id: str, supplied: list[str], defaulted: list[str]
    ) -> list[str] | None: ...
    def get_node(self, name: str) -> dict[str, Any] | None: ...
    def get_node_by_label(self, label: str) -> dict[str, Any] | None: ...
    def resolve_signature(self, labels: list[str]) -> ModelBinding | None: ...
    def get_relationship(self, name: str) -> dict[str, Any] | None: ...
    def get_relationship_by_type(self, type_name: str) -> dict[str, Any] | None: ...
    def has_node(self, name: str) -> bool: ...
    def has_relationship(self, name: str) -> bool: ...
    def remove_node(self, name: str) -> dict[str, Any] | None: ...
    def remove_relationship(self, name: str) -> dict[str, Any] | None: ...
    def node_schemas(self) -> list[dict[str, Any]]: ...
    def relationship_schemas(self) -> list[dict[str, Any]]: ...
    def clear(self) -> None: ...
    def to_json(self) -> str: ...
    def to_schema_document_json(self, extras_json: str | None = None) -> str: ...
    def from_json(self, json_str: str) -> None: ...
    def load_json(self, json_str: str) -> None: ...
    def generate_cypher_ddl(
        self, include_type_constraints: bool = False, model_name: str | None = None
    ) -> list[str]: ...
    def generate_cypher_drop_ddl(
        self, include_type_constraints: bool = False, model_name: str | None = None
    ) -> list[str]: ...
    def generate_memgraph_ddl(self, model_name: str | None = None) -> list[str]: ...
    def generate_memgraph_drop_ddl(self, model_name: str | None = None) -> list[str]: ...
    def generate_gql_graph_type_ddl(
        self, graph_type_name: str, model_names: list[str] | None = None
    ) -> str: ...
    def generate_gql_alter_node_ddl(self, node_name: str) -> str | None: ...
    def generate_gql_alter_rel_ddl(
        self,
        rel_name: str,
        source_label: str | None = None,
        target_label: str | None = None,
    ) -> str | None: ...
    def generate_gql_drop_graph_type_ddl(self, graph_type_name: str) -> str: ...
    def generate_pgq_ddl(
        self,
        graph_name: str,
        model_names: list[str] | None = None,
        dialect: str = "postgres",
    ) -> str: ...
    def generate_table_ddl(
        self,
        model_names: list[str] | None = None,
        dialect: str = "postgres",
    ) -> list[str]: ...
    def generate_pgq_schema_ddl(
        self,
        graph_name: str,
        model_names: list[str] | None = None,
        dialect: str = "postgres",
    ) -> list[str]: ...
    def generate_pgq_drop_ddl(self, graph_name: str, dialect: str = "postgres") -> str: ...
    def generate_cypher25_graph_type_ddl(self, model_names: list[str] | None = None) -> str: ...
    def generate_cypher25_drop_graph_type_ddl(self) -> str: ...
    def generate_index_ddl(
        self,
        dialect: str = "cypher",
        model_names: list[str] | None = None,
        graph_name: str | None = None,
    ) -> list[str]: ...
    def generate_constraint_ddl(
        self,
        dialect: str = "cypher",
        model_names: list[str] | None = None,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]: ...
    def generate_drop_index_ddl(
        self,
        dialect: str = "cypher",
        model_names: list[str] | None = None,
        graph_name: str | None = None,
    ) -> list[str]: ...
    def generate_drop_constraint_ddl(
        self,
        dialect: str = "cypher",
        model_names: list[str] | None = None,
        include_type_constraints: bool = False,
        graph_name: str | None = None,
    ) -> list[str]: ...
    def validate_query(self, query: str, dialect: str | None = None) -> dict[str, Any]: ...
    def __len__(self) -> int: ...

class ArrowStream:
    """Native Apache Arrow C-Data Stream export interface."""

    @property
    def num_rows(self) -> int: ...
    @property
    def num_columns(self) -> int: ...
    @property
    def columns(self) -> list[str]: ...
    @property
    def is_consumed(self) -> bool: ...
    @property
    def _backing(self) -> str: ...
    @property
    def _arrow_materialized(self) -> bool: ...
    def __arrow_c_stream__(self, requested_schema: Any = None) -> Any: ...
    def to_dicts(self) -> list[dict[str, Any]]: ...
    def iter_batches(self, batch_size: int = 10000) -> list[ArrowStream]: ...

class CancelHandle:
    """Thread-safe cooperative cancellation handle for native queries, streams, and transactions."""

    def __init__(self) -> None: ...
    def cancel(self) -> bool: ...
    @property
    def is_cancelled(self) -> bool: ...

class DuckDbStatementInfo:
    """DuckDB statement routing, JSON-cast, and placeholder metadata.

    ``param_spans`` holds ``(start, end, param_start, param_end, name, kind)``
    character offsets. ``kind`` is ``"plain"``, ``"any"``, or ``"all"``.
    """

    @property
    def has_multiple_statements(self) -> bool: ...
    @property
    def needs_duckpgq(self) -> bool: ...
    @property
    def property_graph_ddl(self) -> bool: ...
    @property
    def has_graph_table(self) -> bool: ...
    @property
    def needs_relation(self) -> bool: ...
    @property
    def is_replayable_read(self) -> bool: ...
    @property
    def json_param_names(self) -> list[str]: ...
    @property
    def param_spans(self) -> list[tuple[int, int, int, int, str, str]]: ...

class ServerInfo:
    """Server product, version, and negotiated wire protocol metadata.

    For FalkorDB over Redis, ``version`` keeps the Redis/Valkey server version
    (for example ``"8.10.2"``) and ``module_version`` reports the FalkorDB graph
    module version (for example ``"6.0.4"``), when available. ``to_dict()`` and
    ``repr()`` include ``module_version`` only when it is not ``None``.
    """

    def __init__(
        self,
        product: str | None = None,
        version: str | None = None,
        protocol_version: str | None = None,
        agent: str | None = None,
        module_version: str | None = None,
    ) -> None: ...
    @property
    def product(self) -> str | None: ...
    @property
    def version(self) -> str | None: ...
    @property
    def module_version(self) -> str | None: ...
    @property
    def protocol_version(self) -> str | None: ...
    @property
    def agent(self) -> str | None: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __eq__(self, value: object) -> bool: ...
    def __ne__(self, value: object) -> bool: ...
    def __lt__(self, value: object) -> bool: ...
    def __le__(self, value: object) -> bool: ...
    def __gt__(self, value: object) -> bool: ...
    def __ge__(self, value: object) -> bool: ...
    def __repr__(self) -> str: ...

class NotificationPosition:
    """Source query position attached to a server notification or notice."""

    def __init__(
        self,
        offset: int | None = None,
        line: int | None = None,
        column: int | None = None,
    ) -> None: ...
    @property
    def offset(self) -> int | None: ...
    @property
    def line(self) -> int | None: ...
    @property
    def column(self) -> int | None: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __eq__(self, value: object) -> bool: ...
    def __ne__(self, value: object) -> bool: ...
    def __lt__(self, value: object) -> bool: ...
    def __le__(self, value: object) -> bool: ...
    def __gt__(self, value: object) -> bool: ...
    def __ge__(self, value: object) -> bool: ...
    def __repr__(self) -> str: ...

class QueryNotification:
    """Non-fatal query notification, GQL status notice, or PostgreSQL NOTICE."""

    def __init__(
        self,
        code: str = "",
        title: str = "",
        description: str = "",
        severity: str = "",
        position: NotificationPosition | None = None,
        category: str | None = None,
        gql_status: str | None = None,
    ) -> None: ...
    @property
    def code(self) -> str: ...
    @property
    def title(self) -> str: ...
    @property
    def description(self) -> str: ...
    @property
    def severity(self) -> str: ...
    @property
    def position(self) -> NotificationPosition | None: ...
    @property
    def category(self) -> str | None: ...
    @property
    def gql_status(self) -> str | None: ...
    def to_dict(self) -> dict[str, Any]: ...
    def __eq__(self, value: object) -> bool: ...
    def __ne__(self, value: object) -> bool: ...
    def __lt__(self, value: object) -> bool: ...
    def __le__(self, value: object) -> bool: ...
    def __gt__(self, value: object) -> bool: ...
    def __ge__(self, value: object) -> bool: ...
    def __repr__(self) -> str: ...

class NativeQueryResult:
    """Native query result containing columnar Apache Arrow record batch and execution summary counters."""

    @property
    def columns(self) -> list[str]: ...
    @property
    def num_rows(self) -> int: ...
    @property
    def num_columns(self) -> int: ...
    @property
    def is_consumed(self) -> bool: ...
    @property
    def nodes_created(self) -> int: ...
    @property
    def nodes_deleted(self) -> int: ...
    @property
    def relationships_created(self) -> int: ...
    @property
    def relationships_deleted(self) -> int: ...
    @property
    def properties_set(self) -> int: ...
    @property
    def execution_time_ms(self) -> int: ...
    @property
    def has_notifications(self) -> bool: ...
    @property
    def notifications(self) -> list[QueryNotification]: ...
    @property
    def has_age_columns(self) -> bool: ...
    @property
    def last_bookmark(self) -> str | None: ...
    @property
    def stream(self) -> ArrowStream: ...
    @property
    def records(self) -> list[dict[str, Any]]: ...
    @property
    def summary(self) -> NativeQueryResult: ...
    def __arrow_c_stream__(self, requested_schema: Any = None) -> Any: ...
    def to_dicts(self) -> list[dict[str, Any]]: ...

class NativeResultStream:
    """Pull-based native result stream yielding row-backed ArrowStream chunks on demand."""

    @property
    def columns(self) -> list[str]: ...
    @property
    def is_server_streaming(self) -> bool: ...
    @property
    def is_closed(self) -> bool: ...
    @property
    def is_consumed(self) -> bool: ...
    @property
    def server_info(self) -> ServerInfo: ...
    @property
    def cancel_handle(self) -> CancelHandle: ...
    def cancel(self) -> bool: ...
    @property
    def is_cancelled(self) -> bool: ...
    @property
    def nodes_created(self) -> int: ...
    @property
    def nodes_deleted(self) -> int: ...
    @property
    def relationships_created(self) -> int: ...
    @property
    def relationships_deleted(self) -> int: ...
    @property
    def properties_set(self) -> int: ...
    @property
    def execution_time_ms(self) -> int: ...
    @property
    def has_notifications(self) -> bool: ...
    @property
    def notifications(self) -> list[QueryNotification]: ...
    @property
    def summary(self) -> NativeResultStream: ...
    def next_chunk_sync(self) -> ArrowStream | None: ...
    async def next_chunk(self) -> ArrowStream | None: ...
    def next_dicts_sync(self) -> list[dict[str, Any]] | None: ...
    async def next_dicts(self) -> list[dict[str, Any]] | None: ...
    def close_sync(self) -> None: ...
    async def close(self) -> None: ...
    async def aclose(self) -> None: ...
    def _suppress_drop_warning(self) -> None: ...
    def __iter__(self) -> NativeResultStream: ...
    def __next__(self) -> ArrowStream: ...
    def __aiter__(self) -> NativeResultStream: ...
    async def __anext__(self) -> ArrowStream: ...
    def __enter__(self) -> NativeResultStream: ...
    def __exit__(self, exc_type: Any = None, _exc_val: Any = None, _exc_tb: Any = None) -> bool: ...
    async def __aenter__(self) -> NativeResultStream: ...
    async def __aexit__(
        self, exc_type: Any = None, _exc_val: Any = None, _exc_tb: Any = None
    ) -> bool: ...
    def __arrow_c_stream__(self, requested_schema: Any = None) -> Any: ...

class NativeClient:
    """Native asynchronous Rust network client managing connection pooling and wire protocols.

    TLS is chosen by the URI: ``bolt+s://``, ``bolt+ssc://``, ``rediss://`` and PostgreSQL
    ``?sslmode=...``, with ``tls_ca_file`` (``sslrootcert``), ``tls_cert_file`` (``sslcert``),
    ``tls_key_file`` (``sslkey``) and ``tls_server_name`` query parameters.

    A per-call ``read_only=True`` statement option, and a transaction opened with
    ``begin_transaction_sync(read_only=True)`` or ``begin_transaction(read_only=True)`` on a
    writable client, apply the client-side mutation check unless the server product is
    positively recognised as Neo4j or Memgraph and Voyager opened the session or transaction
    in that engine's enforced read mode.
    """

    def __init__(
        self,
        uri: str,
        min_idle: int = 1,
        max_size: int = 10,
        age: bool = False,
        test_on_acquire: bool = False,
        test_on_idle_after: float | None = 30.0,
        acquire_timeout: float | None = None,
    ) -> None: ...
    @staticmethod
    def connect_with_graph_name(
        uri: str,
        graph_name: str,
        min_idle: int = 1,
        max_size: int = 10,
        age: bool = False,
        acquire_timeout: float | None = None,
    ) -> NativeClient: ...
    @staticmethod
    def connect_read_only(
        uri: str,
        max_size: int = 10,
        age: bool = False,
        acquire_timeout: float | None = None,
        graph_name: str | None = None,
    ) -> NativeClient: ...
    @property
    def read_only(self) -> bool: ...
    @property
    def uri(self) -> str: ...
    @property
    def protocol(self) -> str: ...
    def protocol_version_sync(self) -> str | None: ...
    def server_info_sync(self) -> ServerInfo: ...
    async def server_info(self) -> ServerInfo: ...
    def ensure_pgq_support_sync(self) -> None: ...
    async def ensure_pgq_support(self) -> None: ...
    def execute_sync(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    async def execute(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    def execute_arrow_sync(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    async def execute_arrow(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    def stream_sync(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        fetch_size: int = 4000,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeResultStream: ...
    async def stream(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        fetch_size: int = 4000,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeResultStream: ...
    def _pool_metrics(self) -> dict[str, int]: ...
    def ping_sync(self) -> bool: ...
    async def ping(self) -> bool: ...
    def begin_transaction_sync(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeTransaction: ...
    async def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeTransaction: ...
    def close(self) -> None: ...
    async def close_async(self) -> None: ...

class NativeTransaction:
    """Native explicit database transaction holding one pooled connection.

    Statements inside a transaction opened with ``read_only=True`` keep the client-side
    mutation check on products that do not positively enforce Bolt read mode; recognised
    Neo4j and Memgraph transactions opened in read mode rely on server enforcement.
    """

    @property
    def state(self) -> str: ...
    @property
    def is_active(self) -> bool: ...
    @property
    def supports_savepoints(self) -> bool: ...
    @property
    def has_open_stream(self) -> bool: ...
    @property
    def last_bookmark(self) -> str | None: ...
    @property
    def server_info(self) -> ServerInfo: ...
    def cancel(self) -> bool: ...
    def ensure_pgq_support_sync(self) -> None: ...
    async def ensure_pgq_support(self) -> None: ...
    def execute_sync(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    async def execute(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    def execute_arrow_sync(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    async def execute_arrow(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeQueryResult: ...
    def stream_sync(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        fetch_size: int = 4000,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeResultStream: ...
    async def stream(
        self,
        query: str,
        params: dict[str, Any] | None = None,
        fetch_size: int = 4000,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: dict[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        cancel: CancelHandle | None = None,
        read_only: bool | None = None,
    ) -> NativeResultStream: ...
    def commit_sync(self) -> None: ...
    async def commit(self) -> None: ...
    def rollback_sync(self) -> None: ...
    async def rollback(self) -> None: ...
    def savepoint_sync(self, name: str) -> None: ...
    async def savepoint(self, name: str) -> None: ...
    def rollback_to_savepoint_sync(self, name: str) -> None: ...
    async def rollback_to_savepoint(self, name: str) -> None: ...
    def release_savepoint_sync(self, name: str) -> None: ...
    async def release_savepoint(self, name: str) -> None: ...

class NativeCircuitRouter:
    """Native thread-safe connection circuit breaker and backend routing coordinator."""

    def __init__(
        self,
        failure_threshold: int = 1,
        cooldown_seconds: float = 30.0,
        success_threshold: int = 1,
    ) -> None: ...
    @property
    def state(self) -> str: ...
    def route(self) -> str: ...
    def should_probe(self) -> bool: ...
    def should_route_native(self) -> bool: ...
    def record_failure(self, is_transient: bool = True) -> None: ...
    def record_success(self) -> None: ...
    def record_error(self, error_msg: str) -> bool: ...
    def trip(self) -> None: ...
    def reset(self) -> None: ...
    @property
    def consecutive_failures(self) -> int: ...
    @property
    def consecutive_successes(self) -> int: ...
    @property
    def failure_threshold(self) -> int: ...
    @property
    def cooldown_seconds(self) -> float: ...
    def remaining_cooldown(self) -> float | None: ...
    def snapshot(self) -> dict[str, Any]: ...
    @staticmethod
    def is_semantic_error(error_msg: str) -> bool: ...
    @staticmethod
    def semantic_error_code(error_msg: str) -> str | None: ...
    @staticmethod
    def classify_exception(
        mro_names: list[str],
        message: str,
        native_code: str | None = None,
        exc_code: str | None = None,
    ) -> str: ...
    @staticmethod
    def classify_error(error_msg: str) -> str: ...

def generate_synthetic_stream(count: int) -> ArrowStream: ...
def inspect_native_params(params: dict[str, Any] | None = None) -> str: ...
def inspect_native_wire(
    dialect: str,
    statement: str,
    params: dict[str, Any] | None = None,
    bolt_major: int = 5,
) -> str: ...
def rewrite_pg_placeholders(
    statement: str,
    param_names: Mapping[str, Any] | Collection[str],
    standard_conforming_strings: bool = True,
    engine: str = "postgres",
) -> tuple[str, str, list[tuple[str, bool]]]: ...
def ensure_age_parameters_bound(
    statement: str,
    param_names: Mapping[str, Any] | Collection[str],
    standard_conforming_strings: bool = True,
    engine: str = "age",
) -> None:
    """Raises the native missing-parameter error for a name inside an AGE body.

    The statement must be compiled Apache AGE text (a ``cypher(...)`` call); names
    inside its dollar-quoted body are checked against ``param_names`` exactly as
    the bridge checks ``$name`` placeholders outside it, so an incomplete agtype
    parameter map is refused with the same coded ``INVALID_INPUT`` error. Only a
    ``$$`` or ``$tag$`` dollar-quoted body is checked; a single-quoted body is
    not.
    """
    ...

def ensure_pg_statement_terminated(
    statement: str,
    standard_conforming_strings: bool = True,
    engine: str = "postgres",
) -> None: ...
def pg_has_multiple_statements(
    statement: str, standard_conforming_strings: bool = True
) -> bool: ...
def duckdb_analyze_statement(statement: str) -> DuckDbStatementInfo: ...
def duckdb_has_multiple_statements(statement: str) -> bool: ...
def find_pagination_parameters(statement: str, dialect: str = "sql_postgres") -> list[str]: ...
def dialect_is_cypher_family(dialect: str) -> bool:
    """Returns whether ``dialect`` parses as a Cypher-family dialect."""
    ...

def dialect_is_falkordb(dialect: str) -> bool:
    """Returns whether ``dialect`` parses as the FalkorDB dialect."""
    ...

def version() -> str: ...
def format_timedelta_iso(days: int, seconds: int, microseconds: int) -> str: ...
def pgq_unavailable_guidance(server_version: str | None) -> str: ...
def compile_bulk_create(
    labels: str | list[str] | None = None,
    properties: list[str] | None = None,
    batch_param: str = "batch",
    row_alias: str = "row",
    dialect: str = "cypher",
    graph_name: str | None = None,
    *,
    label: str | list[str] | None = None,
) -> dict[str, Any]: ...
def compile_bulk_merge(
    label: str,
    key_property: str,
    properties: list[str],
    batch_param: str = "batch",
    row_alias: str = "row",
    dialect: str = "cypher",
    graph_name: str | None = None,
) -> dict[str, Any]: ...
def compile_bulk_merge_create_only(
    label: str,
    key_property: str,
    properties: list[str],
    create_only_properties: list[str],
    dialect: str = "cypher",
    graph_name: str | None = None,
) -> dict[str, Any]: ...
def compile_bulk_merge_labels(
    label: str,
    key_property: str,
    properties: list[str],
    create_only_properties: list[str],
    extra_labels: list[str],
    dialect: str = "cypher",
    graph_name: str | None = None,
) -> dict[str, Any]: ...
def compile_bulk_create_rel(
    rel_type: str,
    properties: list[str],
    from_label: str,
    from_key: str,
    to_label: str,
    to_key: str,
    batch_param: str = "batch",
    row_alias: str = "row",
    dialect: str = "cypher",
    graph_name: str | None = None,
) -> dict[str, Any]: ...
def compile_query_from_spec(
    spec: dict[str, Any],
    dialect: str = "cypher",
    graph_name: str | None = None,
    optimize: bool = True,
    optimization_level: str = "standard",
    use_cache: bool = True,
    *,
    engine: str | None = None,
    engine_version: str | None = None,
) -> dict[str, Any]:
    """Compile a Query Spec v1 document to a dialect statement.

    The returned mapping has the same ``statement`` / ``parameters`` contract as
    :meth:`NativeQueryBuilder.compile`: Apache AGE text carries one outer ``%s``
    for the agtype parameter map and leaves a literal ``%`` as a single ``%``,
    while SQL/PGQ text keeps ``$name`` placeholders. For a raw psycopg cursor,
    wrap the returned mapping in ``CompiledQuery`` with the same dialect (or
    compile a ``Query``) and call ``CompiledQuery.for_psycopg()``; when
    parameters are bound it doubles the literal ``%``, and with none it returns
    the text unchanged with ``None`` parameters.

    Any structural failure raises :class:`VoyagerError` with
    ``code == "INVALID_SPEC"``. The JSON Pointer to the offending element is
    available as ``err.path`` and also appears in the message, for example
    ``/matches/0/paths/1/2``. Root ``distinct`` / ``order_by`` / ``skip`` /
    ``offset`` / ``limit`` require a non-empty root ``projections`` list, and a
    query may not end in ``WITH``. Every fixed-arity array rejects items past
    its documented shape at the extra item's path.

    In an expression position every array must be a tagged expression: bare or
    untagged arrays (empty arrays, non-string first elements, or unknown tags)
    are rejected at the array's path. Write a literal list as ``["lit", [...]]``
    and a list of expressions as ``["list", [...]]``. A JSON object there must
    carry an ``expr`` key; only the ``exists`` / ``count`` / ``pattern_comp``
    payloads accept a nested query or path spec.

    Node and edge path steps accept an optional properties object (the 4th node
    item and the 7th edge item) whose values are expressions. Omitted, ``null``
    and ``{}`` mean no properties.

    A ``where`` array whose first element is a string is one expression; one
    whose first element is an array or object is a list of predicates; an empty
    array is an empty predicate list. Both forms compile identically. Parameter
    names accept one optional leading ``$``. Error messages name JSON types
    (``string``, ``number``, ``array``, ...), not Python type reprs. Build and
    emission failures also raise :class:`VoyagerError` (``INVALID_SPEC`` at the
    document root, or the core ``UNSUPPORTED_FEATURE`` / ``UNSUPPORTED_DIALECT``
    code) with AST node kinds named rather than Rust debug dumps.

    ``engine`` and ``engine_version`` are keyword-only and select the engine
    profile and server version for engine-specific compile guards (for example
    ``engine="falkordb"`` and ``engine_version="6.0.4"``). FalkorDB fixed
    releases are 4.22.6 or later on the 4.x line and 6.x releases in
    6.0.0 <= v < 7.0.0; 5.x, 7.x or later, missing and unparseable versions fail
    closed. Leaving them unset keeps dialect emission unchanged. The FalkorDB
    ``UNION``-in-``CALL`` guard runs only on queries compiled by Voyager: raw
    statement strings and precompiled ``CompiledQuery`` objects are sent as
    written and are not AST-inspected.
    """
    ...

def extract_topology_from_query(query: str, dialect: str | None = None) -> dict[str, Any]: ...
def classify_statement_mutations(statement: str) -> dict[str, Any]:
    r"""Classifies a raw statement's mutation footprint.

    The text is also read with Cypher ``\uXXXX`` escapes decoded, for every
    Cypher-family target. Memgraph and FalkorDB decode the escapes inside string
    literals but not outside them, so the decoded reading can add refusals that a
    stricter classifier reports; it can only add mutation and destructive flags:
    it never removes a flag and never lowers ``recognized``, and no property of
    that reading discards a flag it detected. A nested or unterminated block
    comment still reports ``recognized: false`` in this function, but keeps the
    flags from the written and decoded readings, including when the text has no
    escape. The Cypher governance entry point instead keeps ``recognized`` from
    the written Cypher reading.
    """
    ...

def classify_statement_verdict(
    statement: str,
    target: str = "unknown",
    *,
    standard_conforming_strings: bool = True,
) -> dict[str, Any]:
    """Classify a raw statement under ``target`` and return the verdict fields.

    Keys: ``class`` (``"Read"``, ``"ReadPrefixedWrite"``, ``"GraphPatternWrite"``,
    ``"StandaloneWrite"``, ``"Schema"``, ``"Procedure"``, ``"Destructive"`` or
    ``"Unknown"``), ``reason``, ``contains_mutation``, ``contains_destructive``,
    ``contains_schema``, ``recognized``, ``mutation_clause``,
    ``destructive_clause``, ``copy_streaming``, ``read_only_disallowed``,
    ``lexical_error``, ``metadata_unknown_mutation`` and
    ``metadata_unknown_destructive``.

    ``reason`` is ``{"kind": str, "detail": str | None, "offset": int | None}``:
    ``kind`` names the reason (for example ``"DestructiveClause"``), ``detail``
    holds its clause, keyword, procedure name, ``COPY`` direction or lexer error
    name (for example ``"unterminated_string"``), and ``offset`` is the byte
    offset of a ``"LexicalError"`` reason. ``copy_streaming`` is
    ``"from_stdin"``, ``"to_stdout"`` or ``None``. ``lexical_error`` is
    ``(error_name, byte_offset)`` when lexing failed and ``None`` otherwise;
    the same error is reported through ``reason``. ``class`` and ``reason``
    describe the statement classification, and ``evaluate_policy`` and the
    enforcement functions decide from the computed decision class of that same
    classification.
    """
    ...

def enforce_statement_policy(
    statement: str,
    target: str = "unknown",
    *,
    read_only: bool = False,
    protected: bool = False,
    allow_destructive: bool = False,
    server_enforced_ro: bool = False,
    standard_conforming_strings: bool = True,
    engine: str | None = None,
    layer: str = "bridge",
) -> None: ...
def enforce_compiled_policy(
    statement: str,
    parameters: Mapping[str, Any],
    target: str = "unknown",
    *,
    contains_mutation: bool | None = None,
    contains_destructive_mutation: bool | None = None,
    mutation_clause: str | None = None,
    destructive_clause: str | None = None,
    read_only: bool = False,
    protected: bool = False,
    allow_destructive: bool = False,
    server_enforced_ro: bool = False,
    standard_conforming_strings: bool = True,
    engine: str | None = None,
    layer: str = "client",
) -> None: ...
def validate_query_against_schema(
    query: str, registry: NativeSchemaRegistry | None = None, dialect: str | None = None
) -> dict[str, Any]: ...
def validate_graph_name(name: str, dialect: str | None = None) -> str: ...
def quote_sql_ident(ident: str) -> str: ...
def quote_qualified_sql_ident(ident: str) -> str: ...
def quote_duckdb_ident(ident: str) -> str: ...
def get_query_cache_stats() -> dict[str, Any]: ...
def clear_query_cache() -> None: ...
def get_runtime_pid() -> int: ...
def emit_cypher_node_ddl(node: Any, include_type_constraints: bool = False) -> list[str]: ...
def emit_cypher_rel_ddl(rel: Any, include_type_constraints: bool = False) -> list[str]: ...
def emit_cypher_drop_node_ddl(node: Any, include_type_constraints: bool = False) -> list[str]: ...
def emit_cypher_drop_rel_ddl(rel: Any, include_type_constraints: bool = False) -> list[str]: ...
def emit_memgraph_node_ddl(node: Any) -> list[str]: ...
def emit_memgraph_rel_ddl(rel: Any) -> list[str]: ...
def emit_memgraph_drop_node_ddl(node: Any) -> list[str]: ...
def emit_memgraph_drop_rel_ddl(rel: Any) -> list[str]: ...
def emit_gql_alter_node_ddl(node: Any) -> str: ...
def emit_gql_alter_rel_ddl(
    rel: Any, source_label: str | None = None, target_label: str | None = None
) -> str: ...
def emit_gql_graph_type_ddl(
    graph_type_name: str,
    nodes: list[Any] | None = None,
    rels: list[Any] | None = None,
) -> str: ...
def emit_gql_drop_graph_type_ddl(graph_type_name: str) -> str: ...
def emit_pgq_property_graph_ddl(
    graph_name: str,
    nodes: list[Any] | None = None,
    rels: list[Any] | None = None,
    dialect: str = "postgres",
) -> str: ...
def emit_pgq_drop_property_graph_ddl(graph_name: str, dialect: str = "postgres") -> str: ...
def emit_table_ddl(
    nodes: list[Any] | None = None,
    rels: list[Any] | None = None,
    dialect: str = "postgres",
) -> list[str]: ...
def emit_pgq_schema_ddl(
    graph_name: str,
    nodes: list[Any] | None = None,
    rels: list[Any] | None = None,
    dialect: str = "postgres",
) -> list[str]: ...
def emit_cypher25_graph_type_ddl(
    nodes: list[Any] | None = None,
    rels: list[Any] | None = None,
) -> str: ...
def emit_cypher25_drop_graph_type_ddl() -> str: ...
def emit_node_index_ddl(
    node: Any, dialect: str = "cypher", graph_name: str | None = None
) -> list[str]: ...
def emit_rel_index_ddl(
    rel: Any, dialect: str = "cypher", graph_name: str | None = None
) -> list[str]: ...
def emit_node_constraint_ddl(
    node: Any,
    dialect: str = "cypher",
    include_type_constraints: bool = False,
    graph_name: str | None = None,
) -> list[str]: ...
def emit_rel_constraint_ddl(
    rel: Any,
    dialect: str = "cypher",
    include_type_constraints: bool = False,
    graph_name: str | None = None,
) -> list[str]: ...
def emit_node_drop_index_ddl(
    node: Any, dialect: str = "cypher", graph_name: str | None = None
) -> list[str]: ...
def emit_rel_drop_index_ddl(
    rel: Any, dialect: str = "cypher", graph_name: str | None = None
) -> list[str]: ...
def emit_node_drop_constraint_ddl(
    node: Any,
    dialect: str = "cypher",
    include_type_constraints: bool = False,
    graph_name: str | None = None,
) -> list[str]: ...
def emit_rel_drop_constraint_ddl(
    rel: Any,
    dialect: str = "cypher",
    include_type_constraints: bool = False,
    graph_name: str | None = None,
) -> list[str]: ...
def canonical_vector_index_name(label: str, prop: str, dialect: str | None = None) -> str:
    """Returns canonical vector index name. Defaults to Cypher if dialect is omitted or unrecognized."""
    ...

def canonical_fulltext_index_name(
    label: str, properties: list[str], dialect: str | None = None
) -> str:
    """Returns canonical full-text index name. Defaults to Cypher if dialect is omitted or unrecognized."""
    ...

def adapt_tantivy_query(query: str, properties: list[str] = ...) -> str:
    """Adapts a Memgraph MAGE Tantivy query expression using quote-aware lexical scanning."""
    ...

def resolve_fulltext_search(
    dialect: str,
    is_relationship: bool,
    target_name: str,
    falkordb_target: str,
    query_string: str,
    properties: list[str] = ...,
) -> dict[str, str]:
    """Resolves cross-dialect full-text procedure name, target arguments, and query adaptation."""
    ...

def introspect_schema_json(uri: str, sample_size: int = ...) -> str:
    """Connects to a database and returns its live graph schema as a JSON string."""
    ...

def diff_schemas_json(
    declared_json: str,
    observed_json: str,
    engine: str,
    edition: str | None = None,
) -> str:
    """Computes a capability-aware SchemaDiff between two Schema Spec v1 JSON documents."""
    ...

def enable_migration_logging() -> bool:
    """Explicitly enables the Rust migration tracing bridge into voyager_ogm.migrations."""
    ...

def migrate_status_json(
    uri: str,
    migrations_dir: str,
    declared_schema_json: str | None = None,
    options_json: str | None = None,
) -> str:
    """Inspects applied, pending, checksum, lock, and optional live schema drift status as JSON."""
    ...

def migrate_plan_json(
    uri: str,
    migrations_dir: str,
    options_json: str | None = None,
) -> str:
    r"""Computes an exact live database migration plan without acquiring locks or mutating the DB.

    Raw Cypher steps and files store the same written `;`-separated statements as
    before; the safety verdict reads every stored statement as written and with
    its Cypher ``\uXXXX`` escapes decoded, and also reads the whole step text the
    same way, so either reading can only add the destructive flag.
    """
    ...

def migrate_plan_offline_json(
    migrations_dir: str,
    engine: str,
    options_json: str | None = None,
) -> str:
    r"""Computes an offline migration plan for an engine without connecting to a database.

    Raw Cypher steps and files store the same written `;`-separated statements as
    before; the safety verdict reads every stored statement as written and with
    its Cypher ``\uXXXX`` escapes decoded, and also reads the whole step text the
    same way, so either reading can only add the destructive flag.
    """
    ...

def migrate_apply_json(
    uri: str,
    migrations_dir: str,
    options_json: str | None = None,
) -> str:
    """Applies or rolls back migrations against a live database."""
    ...

def migrate_lint_json(
    migrations_dir: str,
    engine: str | None = None,
    edition: str | None = None,
    sum_file: str | None = None,
) -> str:
    """Validates migration graph structure, step safety/reversibility, and compilation offline."""
    ...

def migrate_validate_json(
    migrations_dir: str,
    uri: str | None = None,
    write_sum: bool = ...,
    graph_name: str | None = None,
    sum_file: str | None = None,
    options_json: str | None = None,
) -> str:
    """Validates voyager.sum checksums and optional database revision checksums."""
    ...

def migrate_drift_json(
    uri: str,
    declared_schema_json: str,
    sample_size: int = ...,
    label_prefix: str | None = None,
    graph_name: str | None = None,
    options_json: str | None = None,
) -> str:
    """Computes a live schema drift report comparing declared_schema_json against uri."""
    ...

def migrate_acquire_lock(
    uri: str,
    owner: str,
    ttl_seconds: int = ...,
    graph_name: str | None = None,
) -> None:
    """Acquires the migration lease lock on uri for owner with ttl_seconds."""
    ...

def migrate_release_lock(
    uri: str,
    owner: str,
    graph_name: str | None = None,
) -> None:
    """Releases the migration lease lock on uri held by owner."""
    ...

def load_project_config_json(
    start_dir: str | None = None,
    profile: str | None = None,
    env_file: str | None = None,
    redact: bool = ...,
) -> str:
    """Discovers and resolves project configuration across all layers as JSON."""
    ...

def resolve_project_connection_json(
    start_dir: str | None = None,
    profile: str | None = None,
    env_file: str | None = None,
    resolve_credentials: bool = ...,
) -> str:
    """Resolves project configuration and builds a credential-injected connection URI."""
    ...

def redact_uri_credentials(text: str) -> str:
    """Redacts known-scheme URI userinfo passwords and sensitive query/fragment parameters."""
    ...

def redact_libpq_dsn(text: str) -> str:
    """Redacts ``password=...`` inside space-separated libpq key/value connection strings."""
    ...

def redact_connection_credentials(text: str) -> str:
    """Redacts both known-scheme URIs and libpq key/value DSN passwords."""
    ...

def mask_uri_password(uri: Any) -> str:
    """Masks password credentials in a database URI (any scheme) or libpq DSN."""
    ...

class AstExpr:
    """Native AST Expression node handle wrapping a lightweight AST arena."""

    @staticmethod
    def prop(var: str, prop: str) -> AstExpr: ...
    @staticmethod
    def ident(name: str) -> AstExpr: ...
    @staticmethod
    def label(variable: str, labels: list[str]) -> AstExpr: ...
    @staticmethod
    def literal(val: Any) -> AstExpr: ...
    @staticmethod
    def map_literal(entries: Sequence[tuple[str, object]]) -> AstExpr: ...
    @staticmethod
    def map_projection(target: object, elements: Sequence[object]) -> AstExpr: ...
    @staticmethod
    def lit_date(value: str) -> AstExpr: ...
    @staticmethod
    def lit_datetime(value: str) -> AstExpr: ...
    @staticmethod
    def lit_localdatetime(value: str) -> AstExpr: ...
    @staticmethod
    def lit_time(value: str) -> AstExpr: ...
    @staticmethod
    def lit_localtime(value: str) -> AstExpr: ...
    @staticmethod
    def lit_duration(value: str) -> AstExpr: ...
    @staticmethod
    def lit_point_2d(srid: int, x: float, y: float) -> AstExpr: ...
    @staticmethod
    def lit_point_3d(srid: int, x: float, y: float, z: float) -> AstExpr: ...
    @staticmethod
    def binary(left: Any, op: str, right: Any) -> AstExpr: ...
    @staticmethod
    def unary(op: str, operand: Any) -> AstExpr: ...
    @staticmethod
    def function(name: str, args: list[Any]) -> AstExpr: ...
    def in_(self, other: Any) -> AstExpr: ...
    def not_in(self, other: Any) -> AstExpr: ...
    def contains(self, other: Any) -> AstExpr: ...
    def startswith(self, other: Any) -> AstExpr: ...
    def endswith(self, other: Any) -> AstExpr: ...
    def is_null(self) -> AstExpr: ...
    def is_not_null(self) -> AstExpr: ...
    def __add__(self, value: Any) -> AstExpr: ...
    def __radd__(self, value: Any) -> AstExpr: ...
    def __sub__(self, value: Any) -> AstExpr: ...
    def __rsub__(self, value: Any) -> AstExpr: ...
    def __mul__(self, value: Any) -> AstExpr: ...
    def __rmul__(self, value: Any) -> AstExpr: ...
    def __truediv__(self, value: Any) -> AstExpr: ...
    def __rtruediv__(self, value: Any) -> AstExpr: ...
    def __mod__(self, value: Any) -> AstExpr: ...
    def __rmod__(self, value: Any) -> AstExpr: ...
    def __neg__(self) -> AstExpr: ...
    def __and__(self, value: Any) -> AstExpr: ...
    def __rand__(self, value: Any) -> AstExpr: ...
    def __or__(self, value: Any) -> AstExpr: ...
    def __ror__(self, value: Any) -> AstExpr: ...
    def __xor__(self, value: Any) -> AstExpr: ...
    def __rxor__(self, value: Any) -> AstExpr: ...
    def __invert__(self) -> AstExpr: ...
    def __eq__(self, value: Any) -> AstExpr: ...  # type: ignore[override]  # ty: ignore[incompatible-method-override]
    def __ne__(self, value: Any) -> AstExpr: ...  # type: ignore[override]  # ty: ignore[incompatible-method-override]
    def __lt__(self, value: Any) -> AstExpr: ...
    def __le__(self, value: Any) -> AstExpr: ...
    def __gt__(self, value: Any) -> AstExpr: ...
    def __ge__(self, value: Any) -> AstExpr: ...

class VoyagerError(ValueError):
    """Voyager OGM exception carrying a structured error code."""

    code: str | None
    severity: Literal["error"]
    context: dict[str, Any]
    docs_url: str | None
    path: str | None
    skipped: list[str]
    statement: str | None
    hint: str | None
    position: dict[str, int | None] | None
    @property
    def cause_kind(self) -> Literal["user", "engine", "voyager", "transient"] | None: ...
    def __init__(
        self,
        message: str = ...,
        *args: Any,
        code: str | None = None,
        context: dict[str, Any] | None = None,
        docs_url: str | None = None,
        path: str | None = None,
        skipped: list[str] | None = None,
        **kwargs: Any,
    ) -> None: ...

class VoyagerTransactionError(VoyagerError, RuntimeError):
    """Voyager OGM transaction lifecycle or fail-fast error."""
