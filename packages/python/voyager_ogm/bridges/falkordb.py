"""FalkorDB bridge implementations."""

from __future__ import annotations

import asyncio
import datetime
import math
import time
import uuid
from collections.abc import Mapping, Sequence
from typing import Any

import polars as pl

from voyager_ogm.bridges._governance import enforce_statement_policy
from voyager_ogm.bridges.base import (
    BridgeResult,
    BufferedBridgeStream,
    BulkExecutionResult,
    QuerySummary,
    ServerInfo,
    SyncBridgeStreamAsAsync,
    apply_bridge_options,
    validate_call_options,
    validate_graph_name,
    validate_pagination_parameters,
)
from voyager_ogm.codecs import (
    arrow_table_to_polars,
    normalize_uuid,
    point_param_map,
    records_to_arrow,
)
from voyager_ogm.entities import (
    GraphNode,
    GraphPath,
    GraphRelationship,
    convert_driver_value,
)
from voyager_ogm.errors import (
    ReadOnlyViolation,
    VoyagerError,
    format_diagnostic,
    wrap_driver_error,
)
from voyager_ogm.expressions import _format_timedelta_iso
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.types import Duration, Json, Point


def _bulk_read_only_error() -> ReadOnlyViolation:
    """Builds the coded error for bulk writes on a read-only bridge."""
    return ReadOnlyViolation(
        "bulk execution is not allowed in read-only mode",
        code="READ_ONLY_VIOLATION",
        context={"engine": "falkordb", "layer": "bridge"},
    )


def _adapt_falkordb_value(val: Any) -> Any:
    """Adapts rich parameter values (temporal types, Duration, Point, etc.) for FalkorDB query execution."""
    if isinstance(val, Json):
        return _adapt_falkordb_value(val.value)
    if isinstance(val, uuid.UUID):
        return normalize_uuid(val)
    if isinstance(val, (datetime.date, datetime.time, datetime.datetime)):
        return val.isoformat()
    if isinstance(val, datetime.timedelta):
        # Share the driver encoder with the native save/bulk/ingest and typed
        # literal paths so every FalkorDB write binds the same text.
        return _format_timedelta_iso(val)
    if isinstance(val, Duration):
        return val.to_iso()
    if isinstance(val, Point):
        return point_param_map(val) or val.to_cypher_dict()
    if isinstance(val, dict):
        if "__voyager_spatial__" in val:
            # FalkorDB has no native Point parameter; bind an openCypher point
            # map instead of the JSON string older versions sent (#395).
            point_map = point_param_map(val)
            if point_map is not None:
                return point_map
        return {k: _adapt_falkordb_value(v) for k, v in val.items()}
    if isinstance(val, (list, tuple)):
        return [_adapt_falkordb_value(x) for x in val]
    return val


def _strip_falkordb_utc(value: Any) -> Any:
    """Removes the spurious UTC tzinfo falkordb-py attaches to localdatetime values."""
    if isinstance(value, datetime.datetime) and value.tzinfo is not None:
        return value.replace(tzinfo=None)
    if isinstance(value, GraphNode):
        return GraphNode._from_trusted(
            node_id=value.id,
            element_id=value.element_id,
            labels=value.labels,
            properties={k: _strip_falkordb_utc(v) for k, v in value.properties.items()},
        )
    if isinstance(value, GraphRelationship):
        return GraphRelationship._from_trusted(
            rel_id=value.id,
            element_id=value.element_id,
            rel_type=value.type,
            start_id=value.start_id,
            end_id=value.end_id,
            properties={k: _strip_falkordb_utc(v) for k, v in value.properties.items()},
            start_element_id=value.start_element_id,
            end_element_id=value.end_element_id,
        )
    if isinstance(value, GraphPath):
        return GraphPath._from_trusted(
            tuple(_strip_falkordb_utc(n) for n in value.nodes),
            tuple(_strip_falkordb_utc(r) for r in value.relationships),
        )
    if isinstance(value, list):
        return [_strip_falkordb_utc(item) for item in value]
    if isinstance(value, dict):
        return {k: _strip_falkordb_utc(v) for k, v in value.items()}
    return value


def _falkor_summary(res: Any) -> QuerySummary | None:
    """Extracts execution counters and timing from a FalkorDB QueryResult."""
    stats = getattr(res, "statistics", None)
    if not isinstance(stats, Mapping):
        return None

    def _int_stat(key: str) -> int:
        val = stats.get(key, 0)
        if isinstance(val, bool):
            return 0
        if isinstance(val, (int, float)):
            return max(0, int(val))
        return 0

    exec_raw = stats.get("internal_execution_time", 0.0)
    exec_ms = (
        max(0, round(float(exec_raw)))
        if isinstance(exec_raw, (int, float)) and not isinstance(exec_raw, bool)
        else 0
    )
    return QuerySummary(
        nodes_created=_int_stat("Nodes created"),
        nodes_deleted=_int_stat("Nodes deleted"),
        relationships_created=_int_stat("Relationships created"),
        relationships_deleted=_int_stat("Relationships deleted"),
        properties_set=_int_stat("Properties set"),
        labels_added=_int_stat("Labels added"),
        indexes_added=_int_stat("Indices created"),
        execution_time_ms=exec_ms,
        notifications=(),
    )


def _adapt_falkordb_parameters(params: dict[str, Any]) -> dict[str, Any]:
    """Adapts query parameters for FalkorDB execution."""
    return {k: _adapt_falkordb_value(v) for k, v in params.items()}


def _decode_text(value: object) -> str | None:
    """Decodes a RESP/module metadata key or value to text when possible."""
    if isinstance(value, bytes):
        return value.decode("utf-8", errors="ignore")
    if isinstance(value, str):
        return value
    return None


def _parse_falkordb_module_version(value: object) -> str | None:
    """Decodes the FalkorDB graph module ``ver`` (major*10000 + minor*100 + patch)."""
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        raw = str(value)
    else:
        text = _decode_text(value)
        if text is None:
            return None
        raw = text.strip()
    if len(raw) < 5 or not raw.isascii() or not raw.isdigit():
        return None
    packed = int(raw)
    return f"{packed // 10000}.{(packed // 100) % 100}.{packed % 100}"


def _falkordb_module_version_from_list(modules: object) -> str | None:
    """Extracts the graph module version from a MODULE LIST reply."""
    if not isinstance(modules, Sequence) or isinstance(modules, (str, bytes)):
        return None
    for entry in modules:
        name: object = None
        ver: object = None
        if isinstance(entry, Mapping):
            for key, value in entry.items():
                key_text = _decode_text(key)
                if key_text == "name":
                    name = value
                elif key_text == "ver":
                    ver = value
        elif isinstance(entry, Sequence) and not isinstance(entry, (str, bytes)):
            items = list(entry)
            for index in range(0, len(items) - 1, 2):
                key_text = _decode_text(items[index])
                if key_text == "name":
                    name = items[index + 1]
                elif key_text == "ver":
                    ver = items[index + 1]
        else:
            continue
        name_text = _decode_text(name)
        if name_text is not None and name_text.strip().lower() == "graph":
            return _parse_falkordb_module_version(ver)
    return None


def _parse_falkordb_constraint_command(
    statement: str,
) -> tuple[str, str, str, str, str, tuple[str, ...]] | None:
    """Parses a ``GRAPH.CONSTRAINT CREATE|DROP ...`` command, or returns ``None``."""
    tokens = statement.split()
    if not tokens or tokens[0].upper() != "GRAPH.CONSTRAINT":
        return None
    if len(tokens) < 9:
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR", f"Invalid FalkorDB GRAPH.CONSTRAINT command: {statement}"
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )
    action = tokens[1].upper()
    if action not in ("CREATE", "DROP"):
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                f"Invalid FalkorDB GRAPH.CONSTRAINT subcommand '{tokens[1]}': expected CREATE or DROP",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )
    graph_name = validate_graph_name(tokens[2], dialect="falkordb")
    kind = tokens[3].upper()
    if kind not in ("UNIQUE", "MANDATORY"):
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                f"Invalid FalkorDB constraint kind '{tokens[3]}': expected UNIQUE or MANDATORY",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )
    entity_type = tokens[4].upper()
    if entity_type not in ("NODE", "RELATIONSHIP"):
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                f"Invalid FalkorDB constraint entity type '{tokens[4]}': expected NODE or RELATIONSHIP",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )
    label = tokens[5]
    if tokens[6].upper() != "PROPERTIES":
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                f"Invalid FalkorDB GRAPH.CONSTRAINT command (expected PROPERTIES): {statement}",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )
    try:
        prop_count = int(tokens[7])
    except ValueError as exc:
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                f"Invalid FalkorDB constraint property count '{tokens[7]}': {statement}",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        ) from exc
    props = tuple(tokens[8:])
    if prop_count <= 0 or len(props) != prop_count:
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                f"FalkorDB constraint expected {prop_count} properties, got {len(props)}: {statement}",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )
    return action, graph_name, kind, entity_type, label, props


def _find_constraint_status(
    res: Any,
    kind: str,
    entity_type: str,
    label: str,
    properties: tuple[str, ...],
) -> str | None:
    """Extracts the status of a matching constraint row from ``CALL db.constraints()``."""
    header = getattr(res, "header", None) or ()
    col_names = [
        (str(h[1]) if isinstance(h, (list, tuple)) and len(h) > 1 else str(h)).lower()
        for h in header
    ]

    def _col(name: str, default: int) -> int:
        return col_names.index(name) if name in col_names else default

    type_i = _col("type", 0)
    label_i = _col("label", 1)
    props_i = _col("properties", 2)
    entity_i = _col("entitytype", 3)
    status_i = _col("status", 4)

    for row in getattr(res, "result_set", None) or ():
        if len(row) <= max(type_i, label_i, props_i, entity_i, status_i):
            continue
        row_type = str(row[type_i]).upper()
        row_label = str(row[label_i])
        raw_props = row[props_i]
        row_props = (
            tuple(str(p) for p in raw_props)
            if isinstance(raw_props, (list, tuple))
            else (str(raw_props),)
        )
        row_entity = str(row[entity_i]).upper()
        if (
            row_type == kind
            and row_entity == entity_type
            and row_label == label
            and row_props == properties
        ):
            return str(row[status_i])
    return None


class FalkorDBBridge:
    """FalkorDB driver bridge for graph execution.

    Note:
        FalkorDB / Redis RESP has no out-of-band mid-flight cancel command;
        only per-call server-side ``timeout`` (``TIMEOUT <ms>``) and buffered
        stream cancellation apply. ``Session.cancel()`` emits a warning when
        called on this bridge.
    """

    def __init__(
        self,
        connection: Any,
        graph_name: str = "voyager_graph",
        *,
        read_only: bool = False,
        query_timeout: float | None = None,
    ) -> None:
        """Initializes FalkorDBBridge.

        A FalkorDB server holds several independent named graphs, and every query runs
        against one of them. Without a name this bridge uses ``voyager_graph``, the same
        default as Voyager's native FalkorDB client, so a session reads and writes the
        same graph on either backend.

        Args:
            connection: FalkorDB client or Graph instance.
            graph_name: Name of the graph to use when a FalkorDB client is provided.
                Ignored when a Graph instance is passed; its own name is used.
            read_only: Route queries through ``GRAPH.RO_QUERY`` and reject constraint mutations.
            query_timeout: Optional default per-call timeout in seconds (e.g. from URI
                ``?query_timeout=``). Explicit per-call ``timeout`` wins.
        """
        _, clean_qt, _, _ = validate_call_options(timeout=query_timeout)
        self.dialect = "falkordb"
        self.read_only = bool(read_only)
        self.query_timeout: float | None = clean_qt
        self._graph_name = graph_name
        self._owns_client = False
        if hasattr(connection, "select_graph"):
            self.client = connection
            self.graph = connection.select_graph(graph_name)
        elif hasattr(connection, "query"):
            self.graph = connection
            self.client = getattr(connection, "client", None) or getattr(
                connection, "falkordb", None
            )
            if hasattr(self.graph, "name"):
                self._graph_name = self.graph.name
        else:
            self.graph = connection
            self.client = None

    @property
    def graph_name(self) -> str:
        """Target graph key name."""
        return self._graph_name

    @graph_name.setter
    def graph_name(self, value: str) -> None:
        """Changes the target graph, selecting it again on a FalkorDB client."""
        self._graph_name = value
        client = getattr(self, "client", None)
        if client is not None and hasattr(client, "select_graph"):
            self.graph = client.select_graph(value)

    def execute(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> list[dict[str, Any]]:
        """Executes a Cypher statement on FalkorDB.

        FalkorDB has no out-of-band query cancel packet; when ``timeout`` is provided it
        is forwarded as ``TIMEOUT <ms>`` on ``GRAPH.QUERY``.
        """
        validate_pagination_parameters(statement, parameters, dialect=self.dialect)
        effective_timeout = timeout if timeout is not None else self.query_timeout
        db, to, _, _ = apply_bridge_options(
            "falkordb",
            supported=frozenset({"database", "timeout"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        client = getattr(self, "client", None)
        parsed_constraint = _parse_falkordb_constraint_command(statement)
        if parsed_constraint is not None:
            if self.read_only:
                action = parsed_constraint[0]
                raise wrap_driver_error(
                    RuntimeError(
                        f"FalkorDB GRAPH.CONSTRAINT {action} is not allowed in read-only mode"
                    ),
                    code="READ_ONLY_VIOLATION",
                    message=(
                        f"FalkorDB GRAPH.CONSTRAINT {action} is not allowed in read-only mode"
                    ),
                    engine="falkordb",
                    backend="bridge",
                )
            return self._execute_constraint_command(parsed_constraint, db=db, timeout=to)
        if self.read_only:
            enforce_statement_policy(
                statement,
                "cypher_falkordb",
                read_only=True,
                server_enforced_ro=True,
                engine="falkordb",
                layer="bridge",
            )
        params = _adapt_falkordb_parameters(parameters or {})
        target_graph = (
            client.select_graph(db)
            if (db is not None and client is not None and hasattr(client, "select_graph"))
            else self.graph
        )
        query_kwargs: dict[str, Any] = {}
        if to is not None:
            query_kwargs["timeout"] = max(1, math.ceil(to * 1000))
        if self.read_only and not hasattr(target_graph, "ro_query"):
            raise wrap_driver_error(
                RuntimeError(
                    "FalkorDB driver does not support GRAPH.RO_QUERY, so read-only mode cannot be enforced"
                ),
                code="READ_ONLY_UNSUPPORTED",
                engine="falkordb",
                backend="bridge",
            )
        try:
            if self.read_only:
                res = target_graph.ro_query(statement, params, **query_kwargs)
            else:
                res = target_graph.query(statement, params, **query_kwargs)
        except Exception as e:
            stmt_lower = statement.strip().lower()
            leading = " ".join(stmt_lower.split()[:3])
            is_index_ddl = leading.startswith(
                (
                    "create index",
                    "drop index",
                    "create fulltext index",
                    "drop fulltext index",
                    "create vector index",
                    "drop vector index",
                )
            )
            err_msg = str(e).lower()
            if "ro_query" in err_msg and "read-only" in err_msg:
                raise wrap_driver_error(
                    e, code="READ_ONLY_VIOLATION", engine="falkordb", backend="bridge"
                ) from e
            if "timed out" in err_msg:
                raise wrap_driver_error(
                    e, code="TIMEOUT", engine="falkordb", backend="bridge"
                ) from e
            if is_index_ddl and ("already indexed" in err_msg or "no such index" in err_msg):
                return BridgeResult([], columns=())
            raise

        if not hasattr(res, "header") or not res.header:
            return BridgeResult([], columns=(), summary=_falkor_summary(res))

        col_names = [
            str(h[1]) if isinstance(h, (list, tuple)) and len(h) > 1 else str(h) for h in res.header
        ]
        result_set = getattr(res, "result_set", None)
        summary = _falkor_summary(res)
        if not result_set:
            return BridgeResult([], columns=col_names, summary=summary)

        records: list[dict[str, Any]] = []
        for row in result_set:
            rec: dict[str, Any] = {}
            for col, val in zip(col_names, row, strict=False):
                rec[col] = _strip_falkordb_utc(convert_driver_value(val))
            records.append(rec)
        return BridgeResult(records, columns=col_names, summary=summary)

    def _resolve_command_executor(self) -> Any:
        """Returns a callable accepting Redis command tokens for ``GRAPH.CONSTRAINT``."""
        client = getattr(self, "client", None)
        for target in (
            client,
            getattr(client, "connection", None) if client is not None else None,
            self.graph,
        ):
            exec_fn = getattr(target, "execute_command", None) if target is not None else None
            if callable(exec_fn):
                return exec_fn
        raise VoyagerError(
            format_diagnostic(
                "SCHEMA_ERROR",
                "FalkorDB connection does not expose execute_command() for GRAPH.CONSTRAINT",
            ),
            code="SCHEMA_ERROR",
            context={"engine": "falkordb", "backend": "bridge"},
        )

    def _execute_constraint_command(
        self,
        parsed: tuple[str, str, str, str, str, tuple[str, ...]],
        *,
        db: str | None,
        timeout: float | None,
    ) -> BridgeResult:
        """Executes ``GRAPH.CONSTRAINT CREATE|DROP`` over Redis and awaits completion."""
        action, cmd_graph, kind, entity_type, label, properties = parsed
        target_graph_name = db if db is not None else cmd_graph
        entity_desc = "relationship type" if entity_type == "RELATIONSHIP" else "node label"
        props_joined = ", ".join(properties)
        exec_fn = self._resolve_command_executor()
        cmd_args = (
            "GRAPH.CONSTRAINT",
            action,
            target_graph_name,
            kind,
            entity_type,
            label,
            "PROPERTIES",
            str(len(properties)),
            *properties,
        )

        already_existed = False
        try:
            exec_fn(*cmd_args)
        except Exception as exc:
            err_lower = str(exc).lower()
            if action == "DROP" and (
                "no such constraint" in err_lower or "does not exist" in err_lower
            ):
                return BridgeResult([], columns=())
            if action == "CREATE" and "constraint already exists" in err_lower:
                already_existed = True
            else:
                wrapped = wrap_driver_error(
                    exc,
                    code="SCHEMA_ERROR",
                    message=(
                        f"FalkorDB {kind} constraint {action} failed on {entity_desc} "
                        f"'{label}' (properties: {props_joined}) in graph '{target_graph_name}': "
                        f"{exc}"
                    ),
                    engine="falkordb",
                    backend="bridge",
                    extra_context={"label": label, "properties": list(properties)},
                )
                raise wrapped from wrapped.__cause__

        if action == "DROP":
            return BridgeResult([], columns=())

        client = getattr(self, "client", None)
        poll_graph = (
            client.select_graph(target_graph_name)
            if (client is not None and hasattr(client, "select_graph"))
            else self.graph
        )
        ro_fn = getattr(poll_graph, "ro_query", None) or poll_graph.query
        effective_timeout = timeout if timeout is not None else 30.0
        deadline = time.monotonic() + effective_timeout
        poll_interval = 0.025

        while True:
            res = ro_fn("CALL db.constraints() YIELD type, label, properties, entitytype, status")
            status = _find_constraint_status(res, kind, entity_type, label, properties)
            if status is not None:
                status_upper = status.upper()
                if status_upper == "OPERATIONAL":
                    return BridgeResult([], columns=())
                if status_upper == "FAILED":
                    raise VoyagerError(
                        format_diagnostic(
                            "SCHEMA_ERROR",
                            f"FalkorDB {kind} constraint on {entity_desc} '{label}' "
                            f"(properties: {props_joined}) failed on graph "
                            f"'{target_graph_name}' (status: FAILED; existing data may "
                            f"violate the constraint)",
                        ),
                        code="SCHEMA_ERROR",
                        context={
                            "engine": "falkordb",
                            "backend": "bridge",
                            "label": label,
                            "properties": list(properties),
                        },
                    )
            elif already_existed:
                return BridgeResult([], columns=())

            now = time.monotonic()
            if now >= deadline:
                raise VoyagerError(
                    format_diagnostic(
                        "TIMEOUT",
                        f"Timed out after {effective_timeout:.3f}s waiting for FalkorDB "
                        f"{kind} constraint on {entity_desc} '{label}' (properties: "
                        f"{props_joined}) on graph '{target_graph_name}' to become OPERATIONAL",
                    ),
                    code="TIMEOUT",
                    context={
                        "engine": "falkordb",
                        "backend": "bridge",
                        "label": label,
                        "properties": list(properties),
                    },
                )
            time.sleep(min(poll_interval, deadline - now))

    def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> BufferedBridgeStream:
        """Slices a fully-buffered FalkorDB result into ``fetch_size``-row batches."""
        return BufferedBridgeStream.from_records(
            self.execute(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            fetch_size,
        )

    def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> Any:
        """Executes Cypher statement and returns a canonical Apache Arrow Table."""
        return records_to_arrow(
            self.execute(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
        )

    def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> pl.DataFrame:
        """Executes Cypher statement and returns Polars DataFrame."""
        return arrow_table_to_polars(
            self.execute_to_arrow(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
        )

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes bulk batch ingestion on FalkorDB.

        Args:
            plan_or_statement: BulkIngestionPlan or query statement.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult summary.
        """
        if self.read_only:
            raise _bulk_read_only_error()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0

        if isinstance(plan_or_statement, str):
            statement = plan_or_statement
            batch_list = batches or []
            total_batches = len(batch_list)
            for b in batch_list:
                batch_data = b.get("batch", [])
                total_records += len(batch_data)
                self.graph.query(statement, _adapt_falkordb_parameters(b))
        else:
            statement = plan_or_statement.statement
            for batch_item in plan_or_statement:
                total_batches += 1
                batch_data = batch_item.parameters.get("batch", [])
                total_records += len(batch_data)
                self.graph.query(
                    batch_item.statement, _adapt_falkordb_parameters(batch_item.parameters)
                )

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    def begin_transaction(self) -> Any:
        """Raises because FalkorDB/Redis cannot provide transactional rollback."""
        raise RuntimeError(
            "FalkorDB does not support transactions: Redis MULTI/EXEC cannot provide "
            "rollback or read-your-writes"
        )

    def ping(self) -> bool:
        """Pings FalkorDB to verify connection liveness."""
        try:
            self.graph.query("RETURN 1")
            return True
        except Exception:
            return False

    def _read_falkordb_module_version(self) -> str | None:
        """Reads the FalkorDB graph module version from the current connection.

        The lookup is not cached: each call reads ``MODULE LIST`` (or the
        connection's ``execute_command`` fallback) so a pool reconnect or
        failover is revalidated. A failed or empty lookup returns ``None`` and
        the guard fails closed; the next ``server_info()`` retries.
        """
        client = getattr(self, "client", None)
        conn = getattr(client, "connection", None) if client is not None else None
        target = conn if conn is not None else client
        modules: object = None
        if target is not None:
            module_list = getattr(target, "module_list", None)
            try:
                if callable(module_list):
                    modules = module_list()
                else:
                    execute = getattr(target, "execute_command", None)
                    if callable(execute):
                        modules = execute("MODULE", "LIST")
            except Exception:
                modules = None
        return _falkordb_module_version_from_list(modules)

    def server_info(self) -> ServerInfo:
        """Returns FalkorDB product, Redis version, graph module version, and RESP protocol."""
        client = getattr(self, "client", None)
        conn = getattr(client, "connection", None) if client is not None else None
        version: str | None = None
        protocol_version: str | None = None
        if conn is not None:
            info_fn = getattr(conn, "info", None)
            if callable(info_fn):
                try:
                    info = info_fn("server")
                    if isinstance(info, Mapping):
                        for key in ("falkor_version", "redis_version", "version", "server_version"):
                            val = info.get(key)
                            if isinstance(val, (str, bytes)):
                                text = val.decode() if isinstance(val, bytes) else val
                                if text:
                                    version = text
                                    break
                except Exception:
                    pass
            proto = getattr(getattr(conn, "connection_pool", None), "connection_kwargs", {}).get(
                "protocol"
            )
            if proto in (2, 3, "2", "3"):
                protocol_version = f"RESP{proto}"
        return ServerInfo(
            product="FalkorDB",
            version=version,
            module_version=self._read_falkordb_module_version(),
            protocol_version=protocol_version,
            agent=None,
        )

    def close(self) -> None:
        """Closes a FalkorDB client and pool this bridge created for a URI."""
        if self.client and getattr(self, "_owns_client", False) and hasattr(self.client, "close"):
            try:
                self.client.close()
            except Exception:
                pass
            connection = getattr(self.client, "connection", None)
            if not getattr(connection, "auto_close_connection_pool", False):
                pool = getattr(connection, "connection_pool", None)
                close_pool = getattr(pool, "close", None)
                if callable(close_pool):
                    try:
                        close_pool()
                    except Exception:
                        pass
            self._owns_client = False
        elif self.client is None and hasattr(self.graph, "close"):
            try:
                self.graph.close()
            except Exception:
                pass


class AsyncFalkorDBBridge:
    """Asynchronous FalkorDB driver bridge using asyncio worker threads."""

    def __init__(
        self,
        connection: Any,
        graph_name: str = "voyager_graph",
        *,
        read_only: bool = False,
        query_timeout: float | None = None,
    ) -> None:
        """Initializes AsyncFalkorDBBridge.

        Args:
            connection: FalkorDB client or Graph instance.
            graph_name: Target graph key name if a FalkorDB instance is provided.
                Defaults to ``voyager_graph``, matching ``FalkorDBBridge`` and the
                native FalkorDB client.
            read_only: Route queries through ``GRAPH.RO_QUERY``.
            query_timeout: Optional default per-call timeout in seconds (e.g. from URI
                ``?query_timeout=``). Explicit per-call ``timeout`` wins.
        """
        self.sync_bridge = FalkorDBBridge(
            connection,
            graph_name=graph_name,
            read_only=read_only,
            query_timeout=query_timeout,
        )

    @property
    def query_timeout(self) -> float | None:
        """Default per-call timeout in seconds, or None."""
        return self.sync_bridge.query_timeout

    @query_timeout.setter
    def query_timeout(self, value: float | None) -> None:
        _, clean_qt, _, _ = validate_call_options(timeout=value)
        self.sync_bridge.query_timeout = clean_qt

    @property
    def read_only(self) -> bool:
        """Whether read-only mode (``GRAPH.RO_QUERY``) is enabled."""
        return self.sync_bridge.read_only

    @read_only.setter
    def read_only(self, value: bool) -> None:
        self.sync_bridge.read_only = bool(value)

    @property
    def dialect(self) -> str:
        """Default query dialect for a FalkorDB session."""
        return self.sync_bridge.dialect

    @property
    def graph_name(self) -> str:
        """Target graph key name."""
        return self.sync_bridge.graph_name

    @graph_name.setter
    def graph_name(self, value: str) -> None:
        """Target graph key name, forwarded to the wrapped synchronous bridge."""
        self.sync_bridge.graph_name = value

    async def execute(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> list[dict[str, Any]]:
        """Asynchronously executes query."""
        effective_timeout = timeout if timeout is not None else self.sync_bridge.query_timeout
        db, to, _, _ = apply_bridge_options(
            "falkordb",
            supported=frozenset({"database", "timeout"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        return await asyncio.to_thread(
            lambda: self.sync_bridge.execute(statement, parameters, database=db, timeout=to)
        )

    async def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> SyncBridgeStreamAsAsync:
        """Slices a fully-buffered FalkorDB result into batches off the event loop."""
        effective_timeout = timeout if timeout is not None else self.sync_bridge.query_timeout
        db, to, _, _ = apply_bridge_options(
            "falkordb",
            supported=frozenset({"database", "timeout"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        stream = await asyncio.to_thread(
            lambda: self.sync_bridge.stream(
                statement, parameters, fetch_size, database=db, timeout=to
            )
        )
        return SyncBridgeStreamAsAsync(stream, offload=True)

    async def execute_to_arrow(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> Any:
        """Asynchronously executes query returning a canonical Apache Arrow Table."""
        effective_timeout = timeout if timeout is not None else self.sync_bridge.query_timeout
        db, to, _, _ = apply_bridge_options(
            "falkordb",
            supported=frozenset({"database", "timeout"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        return await asyncio.to_thread(
            lambda: self.sync_bridge.execute_to_arrow(
                statement, parameters, database=db, timeout=to
            )
        )

    async def execute_to_polars(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> pl.DataFrame:
        """Asynchronously streams query results to Polars DataFrame."""
        effective_timeout = timeout if timeout is not None else self.sync_bridge.query_timeout
        db, to, _, _ = apply_bridge_options(
            "falkordb",
            supported=frozenset({"database", "timeout"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        return await asyncio.to_thread(
            lambda: self.sync_bridge.execute_to_polars(
                statement, parameters, database=db, timeout=to
            )
        )

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Asynchronously executes bulk ingestion plan."""
        return await asyncio.to_thread(self.sync_bridge.execute_bulk, plan_or_statement, batches)

    async def begin_transaction(self) -> Any:
        """Raises because FalkorDB/Redis cannot provide transactional rollback."""
        raise RuntimeError(
            "FalkorDB does not support transactions: Redis MULTI/EXEC cannot provide "
            "rollback or read-your-writes"
        )

    async def ping(self) -> bool:
        """Pings FalkorDB asynchronously to verify connection liveness."""
        return await asyncio.to_thread(self.sync_bridge.ping)

    async def server_info(self) -> ServerInfo:
        """Asynchronously returns FalkorDB server info."""
        return await asyncio.to_thread(self.sync_bridge.server_info)

    async def close(self) -> None:
        """Closes FalkorDB connection asynchronously."""
        await asyncio.to_thread(self.sync_bridge.close)
