"""Neo4j and Memgraph Bolt bridge implementations."""

from __future__ import annotations

import asyncio
import datetime
import inspect
import time
import uuid
from collections.abc import Mapping, Sequence
from typing import Any, LiteralString, cast

import polars as pl

from voyager_ogm.bridges._governance import (
    reject_bolt_read_only_mutation as _reject_bolt_read_only_mutation,
)
from voyager_ogm.bridges.base import (
    AsyncBridgeStream,
    BridgeResult,
    BridgeStreamChunk,
    BulkExecutionResult,
    GeneratorBridgeStream,
    NotificationPosition,
    QueryNotification,
    QuerySummary,
    ServerInfo,
    _infer_record_columns,
    apply_bridge_options,
    validate_call_options,
    validate_pagination_parameters,
)
from voyager_ogm.codecs import (
    arrow_table_to_polars,
    normalize_uuid,
    records_to_arrow,
    zoneinfo_key,
)
from voyager_ogm.entities import convert_driver_value
from voyager_ogm.errors import (
    ReadOnlyViolation,
    VoyagerError,
    VoyagerRuntimeError,
    _transaction_error,
    emit_driver_option_ignored_warning,
    wrap_driver_error,
)
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.types import Duration, Json


def _bulk_read_only_error() -> ReadOnlyViolation:
    """Builds the coded error for bulk writes on a read-only bridge."""
    return ReadOnlyViolation(
        "bulk execution is not allowed in read-only mode",
        code="READ_ONLY_VIOLATION",
        context={"engine": "neo4j", "layer": "bridge"},
    )


def _adapt_bolt_time(val: datetime.time) -> Any:
    """Converts an offset-aware Python time to ``neo4j.time.Time`` with a fixed offset.

    The official driver rejects ``datetime.timezone`` objects passed on a plain
    ``datetime.time`` because it calls ``tzinfo.utcoffset`` with a ``Time``
    instance.  ``pytz.FixedOffset`` accepts any object and keeps the offset.
    """
    try:
        from neo4j.time import Time as Neo4jTime
    except ImportError:
        return None
    offset = val.utcoffset()
    if offset is None:
        return None
    try:
        import importlib

        pytz = importlib.import_module("pytz")
    except ImportError:
        return None
    minutes = int(offset.total_seconds() // 60)
    return Neo4jTime(
        val.hour,
        val.minute,
        val.second,
        val.microsecond * 1_000,
        tzinfo=pytz.FixedOffset(minutes),
    )


def _adapt_bolt_zoneinfo_datetime(val: datetime.datetime) -> Any:
    """Converts a ``zoneinfo.ZoneInfo`` datetime to a driver-safe ``DateTime``.

    ``neo4j`` 6.1.0 can segfault while serialising a raw ``ZoneInfo`` value.
    Converting through a ``pytz`` zone mirrors the official client conversion,
    keeps the zone name, and preserves ``fold`` on DST fall-back instants.
    """
    key = zoneinfo_key(val)
    if key is None:
        return None
    try:
        from neo4j.time import DateTime as Neo4jDateTime
    except ImportError:
        return None
    try:
        import importlib

        pytz = importlib.import_module("pytz")
    except ImportError:
        # Keeping the instant is safer than handing raw ZoneInfo back to the
        # driver; the IANA zone name is lost on this fallback path.
        offset = val.utcoffset()
        if offset is None:
            return None
        return val.replace(tzinfo=datetime.timezone(offset))
    localized = pytz.timezone(key).localize(val.replace(tzinfo=None), is_dst=not bool(val.fold))
    return Neo4jDateTime(
        localized.year,
        localized.month,
        localized.day,
        localized.hour,
        localized.minute,
        localized.second,
        localized.microsecond * 1_000,
        tzinfo=localized.tzinfo,
    )


def _adapt_bolt_value(val: Any) -> Any:
    """Adapts Voyager Duration, Json, UUID, temporal and tagged spatial values to Bolt driver objects."""
    if isinstance(val, Json):
        return _adapt_bolt_value(val.value)
    if isinstance(val, uuid.UUID):
        return normalize_uuid(val)
    if isinstance(val, datetime.datetime):
        adapted_datetime = _adapt_bolt_zoneinfo_datetime(val)
        if adapted_datetime is not None:
            return adapted_datetime
    elif isinstance(val, datetime.time):
        adapted_time = _adapt_bolt_time(val)
        if adapted_time is not None:
            return adapted_time
    if isinstance(val, Duration):
        try:
            from neo4j.time import Duration as Neo4jDuration

            return Neo4jDuration(
                months=val.months,
                days=val.days,
                seconds=val.seconds,
                nanoseconds=val.nanoseconds,
            )
        except ImportError:
            return val.to_iso()

    try:
        from neo4j.spatial import CartesianPoint, WGS84Point
    except ImportError:
        if isinstance(val, dict):
            if "__voyager_spatial__" in val:
                return val["__voyager_spatial__"]
            return {k: _adapt_bolt_value(v) for k, v in val.items()}
        if isinstance(val, (list, tuple)):
            return [_adapt_bolt_value(x) for x in val]
        return val

    from voyager_ogm.types import WGS_84_2D, WGS_84_3D, Point

    if isinstance(val, Point):
        if val.is_geographic:
            lat = float(val.latitude) if val.latitude is not None else float(val.y)
            lon = float(val.longitude) if val.longitude is not None else float(val.x)
            if val.is_3d and val.height is not None:
                return WGS84Point((lon, lat, float(val.height)))
            return WGS84Point((lon, lat))
        else:
            if val.is_3d and val.z is not None:
                return CartesianPoint((float(val.x), float(val.y), float(val.z)))
            return CartesianPoint((float(val.x), float(val.y)))

    if isinstance(val, dict):
        if "__voyager_spatial__" in val:
            sp = val["__voyager_spatial__"]
            if not isinstance(sp, dict):
                return sp
            srid = sp.get("srid")
            is_geo = (
                (srid in (WGS_84_2D, WGS_84_3D))
                if srid
                else ("latitude" in sp or "longitude" in sp)
            )
            if is_geo:
                lat_raw = sp.get("latitude") if "latitude" in sp else sp.get("y")
                lon_raw = sp.get("longitude") if "longitude" in sp else sp.get("x")
                if lat_raw is None or lon_raw is None:
                    raise ValueError(
                        f"Geographic spatial data missing required latitude/longitude: {sp}"
                    )
                lat = float(lat_raw)
                lon = float(lon_raw)
                height = sp.get("height", sp.get("z"))
                if height is not None:
                    return WGS84Point((lon, lat, float(height)))
                return WGS84Point((lon, lat))
            else:
                if "x" not in sp or "y" not in sp or sp["x"] is None or sp["y"] is None:
                    raise ValueError(
                        f"Cartesian spatial data missing required 'x' or 'y' coordinate: {sp}"
                    )
                x = float(sp["x"])
                y = float(sp["y"])
                z = sp.get("z")
                if z is not None:
                    return CartesianPoint((x, y, float(z)))
                return CartesianPoint((x, y))
        return {k: _adapt_bolt_value(v) for k, v in val.items()}

    if isinstance(val, (list, tuple)):
        return [_adapt_bolt_value(x) for x in val]

    return val


def _adapt_bolt_parameters(params: dict[str, Any]) -> dict[str, Any]:
    """Adapts statement and batch parameters for Bolt protocol execution, converting tagged spatial values to native spatial points."""
    return {k: _adapt_bolt_value(v) for k, v in params.items()}


def _normalize_bolt_record(record: Any) -> dict[str, Any]:
    """Extracts record dictionary from Bolt Record, converting entities to GraphNode/GraphRelationship/GraphPath."""
    if isinstance(record, dict):
        return {k: convert_driver_value(v) for k, v in record.items()}
    items_fn = getattr(record, "items", None)
    if callable(items_fn):
        return {k: convert_driver_value(v) for k, v in items_fn()}
    raw = dict(record.data()) if hasattr(record, "data") else dict(record)
    return {k: convert_driver_value(v) for k, v in raw.items()}


def _bolt_result_keys(result: Any) -> tuple[str, ...]:
    """Extracts ordered column keys from a Bolt Result if exposed by the driver."""
    keys_fn = getattr(result, "keys", None)
    if callable(keys_fn):
        return tuple(str(k) for k in keys_fn())
    return ()


def _safe_int(value: Any, default: int = 0) -> int:
    """Returns ``int(value)`` when ``value`` is a real int/float, else ``default``."""
    if isinstance(value, bool):
        return default
    if isinstance(value, (int, float)):
        return max(0, int(value))
    return default


def _parse_neo4j_position(pos: Any) -> NotificationPosition | None:
    """Maps a Neo4j driver SummaryInputPosition or position dict to NotificationPosition."""
    if pos is None:
        return None
    if isinstance(pos, Mapping):
        off = pos.get("offset")
        line = pos.get("line")
        col = pos.get("column")
    else:
        off = getattr(pos, "offset", None)
        line = getattr(pos, "line", None)
        col = getattr(pos, "column", None)
    off_i = _safe_int(off, -1) if off is not None and not isinstance(off, bool) else -1
    line_i = _safe_int(line, -1) if line is not None and not isinstance(line, bool) else -1
    col_i = _safe_int(col, -1) if col is not None and not isinstance(col, bool) else -1
    if off_i < 0 and line_i < 0 and col_i < 0:
        return None
    return NotificationPosition(
        offset=off_i if off_i >= 0 else None,
        line=line_i if line_i >= 0 else None,
        column=col_i if col_i >= 0 else None,
    )


def _neo4j_summary_to_voyager(summary: Any) -> QuerySummary | None:
    """Extracts counters, timing, and notifications/GQL statuses from a neo4j ResultSummary."""
    if summary is None:
        return None
    counters = getattr(summary, "counters", None)
    nodes_created = _safe_int(getattr(counters, "nodes_created", 0))
    nodes_deleted = _safe_int(getattr(counters, "nodes_deleted", 0))
    rels_created = _safe_int(getattr(counters, "relationships_created", 0))
    rels_deleted = _safe_int(getattr(counters, "relationships_deleted", 0))
    props_set = _safe_int(getattr(counters, "properties_set", 0))
    labels_added = _safe_int(getattr(counters, "labels_added", 0))
    labels_removed = _safe_int(getattr(counters, "labels_removed", 0))
    indexes_added = _safe_int(getattr(counters, "indexes_added", 0))
    constraints_added = _safe_int(getattr(counters, "constraints_added", 0))
    avail = _safe_int(getattr(summary, "result_available_after", 0))
    consumed = _safe_int(getattr(summary, "result_consumed_after", 0))

    notifs: list[QueryNotification] = []
    gql_objs = getattr(summary, "gql_status_objects", None)
    used_gql = False
    if isinstance(gql_objs, (list, tuple)):
        used_gql = True
        for obj in gql_objs:
            if not getattr(obj, "is_notification", False):
                continue
            gql_status = getattr(obj, "gql_status", None)
            gql_str = gql_status if isinstance(gql_status, str) else None
            neo4j_code = getattr(obj, "neo4j_code", None)
            code = neo4j_code if isinstance(neo4j_code, str) and neo4j_code else (gql_str or "")
            raw_cls = getattr(obj, "raw_classification", None)
            category = raw_cls if isinstance(raw_cls, str) and raw_cls else None
            title_raw = getattr(obj, "title", None)
            title = (
                title_raw
                if isinstance(title_raw, str) and title_raw
                else (category or gql_str or code)
            )
            desc_raw = getattr(obj, "status_description", None)
            desc = desc_raw if isinstance(desc_raw, str) else ""
            raw_sev = getattr(obj, "raw_severity", None)
            if isinstance(raw_sev, str):
                sev = raw_sev
            else:
                sev_enum = getattr(obj, "severity", None)
                sev_val = getattr(sev_enum, "value", None)
                sev = sev_val if isinstance(sev_val, str) else ""
            pos = _parse_neo4j_position(getattr(obj, "position", None))
            notifs.append(
                QueryNotification(
                    code=code,
                    title=title,
                    description=desc,
                    severity=sev,
                    position=pos,
                    category=category,
                    gql_status=gql_str,
                )
            )

    if not used_gql:
        raw_notifs = getattr(summary, "notifications", None)
        if isinstance(raw_notifs, (list, tuple)):
            for item in raw_notifs:
                if not isinstance(item, Mapping):
                    continue
                notifs.append(
                    QueryNotification(
                        code=str(item.get("code") or ""),
                        title=str(item.get("title") or ""),
                        description=str(item.get("description") or ""),
                        severity=str(item.get("severity") or ""),
                        position=_parse_neo4j_position(item.get("position")),
                        category=(
                            str(item["category"]) if isinstance(item.get("category"), str) else None
                        ),
                        gql_status=None,
                    )
                )

    return QuerySummary(
        nodes_created=nodes_created,
        nodes_deleted=nodes_deleted,
        relationships_created=rels_created,
        relationships_deleted=rels_deleted,
        properties_set=props_set,
        labels_added=labels_added,
        labels_removed=labels_removed,
        indexes_added=indexes_added,
        constraints_added=constraints_added,
        execution_time_ms=avail + consumed,
        notifications=tuple(notifs),
    )


def _is_canonical_uuid_connection_id(value: str | None) -> bool:
    """Whether ``value`` is a canonical hyphenated UUID connection id."""
    if value is None or len(value) != 36:
        return False
    hex_digits = "0123456789abcdefABCDEF"
    return all(
        char == "-" if index in (8, 13, 18, 23) else char in hex_digits
        for index, char in enumerate(value)
    )


def _is_falkordb_compatibility_agent(agent: str | None) -> bool:
    """Whether ``agent`` is FalkorDB's Neo4j 5.13 compatibility agent."""
    if agent is None or "/" not in agent:
        return False
    prefix, version = agent.strip().split("/", 1)
    if prefix.strip().lower() != "neo4j":
        return False
    version = version.strip()
    patch = version.removeprefix("5.13.")
    return version.startswith("5.13.") and bool(patch) and patch.isascii() and patch.isdigit()


def _neo4j_server_connection_id(info: Any) -> str | None:
    """Reads the HELLO ``connection_id`` recorded by the vendor ServerInfo."""
    metadata = getattr(info, "_metadata", None)
    if isinstance(metadata, Mapping):
        connection_id = metadata.get("connection_id")
        if isinstance(connection_id, str):
            return connection_id
    return None


def _server_info_from_neo4j(info: Any) -> ServerInfo:
    """Maps a neo4j driver ServerInfo object into Voyager's ServerInfo."""
    if info is None:
        return ServerInfo()
    raw_agent = getattr(info, "agent", None)
    agent = raw_agent if isinstance(raw_agent, str) and raw_agent else None
    raw_proto = getattr(info, "protocol_version", None)
    if isinstance(raw_proto, tuple) and len(raw_proto) >= 2:
        protocol_version: str | None = f"{raw_proto[0]}.{raw_proto[1]}"
    elif isinstance(raw_proto, str) and raw_proto:
        protocol_version = raw_proto
    else:
        protocol_version = None
    connection_id = _neo4j_server_connection_id(info)
    product: str | None = None
    version: str | None = None
    if agent is not None:
        if "memgraph" in agent.lower():
            product = "Memgraph"
            if "/" in agent:
                prefix, rest = agent.split("/", 1)
                if prefix.strip().lower() == "memgraph" and rest.strip():
                    version = rest.strip()
        elif "falkor" in agent.lower():
            product = "FalkorDB"
            if "/" in agent:
                _, rest = agent.split("/", 1)
                if rest.strip():
                    version = rest.strip()
        elif _is_falkordb_compatibility_agent(agent) and _is_canonical_uuid_connection_id(
            connection_id
        ):
            product = "FalkorDB"
        elif "/" in agent:
            prod, ver = agent.split("/", 1)
            product = prod.strip() or None
            version = ver.strip() or None
        else:
            product = agent.strip() or None
    return ServerInfo(
        product=product,
        version=version,
        protocol_version=protocol_version,
        agent=agent,
    )


def _is_falkordb_server_info(info: ServerInfo) -> bool:
    """Whether ``info`` reports the FalkorDB server product."""
    product = info.product
    return isinstance(product, str) and product.lower() == "falkordb"


_FALKORDB_BOLT_TX_MESSAGE = (
    "FalkorDB does not support transactions over Bolt: Bolt ROLLBACK is not honoured; "
    "use auto-commit statements or a redis:// URI"
)


def _falkordb_bolt_transaction_error() -> VoyagerRuntimeError:
    """Builds the coded error for explicit transactions on FalkorDB over Bolt."""
    return VoyagerRuntimeError(
        _FALKORDB_BOLT_TX_MESSAGE,
        code="UNSUPPORTED_FEATURE",
        context={"engine": "falkordb", "backend": "bridge"},
    )


def _is_memgraph_server_info(info: ServerInfo) -> bool:
    """Whether ``info`` reports the Memgraph server product."""
    product = info.product
    return isinstance(product, str) and product.lower() == "memgraph"


def _bolt_read_only_client_check(info: ServerInfo) -> bool:
    """Whether ``info`` needs the client-side read-only mutation check.

    Only Neo4j and Memgraph enforce Bolt read mode. FalkorDB over Bolt, an
    unrecognised product, and a missing or blank product fail closed instead of
    assuming server enforcement.
    """
    product = info.product
    if not isinstance(product, str):
        return True
    return product.strip().lower() not in ("neo4j", "memgraph")


def _driver_server_info(driver: Any) -> ServerInfo:
    """Reads ``ServerInfo`` from a Bolt driver that exposes ``get_server_info``."""
    get_info = getattr(driver, "get_server_info", None)
    if callable(get_info):
        return _server_info_from_neo4j(get_info())
    return ServerInfo()


def _bolt_pool_connections(driver: object) -> list[object]:
    """Returns pooled Bolt connections from a vendor driver when exposed."""
    pool = getattr(driver, "_pool", None)
    connections = getattr(pool, "connections", None)
    if not isinstance(connections, dict):
        return []
    result: list[object] = []
    for bucket in list(connections.values()):
        try:
            items = list(bucket)
        except TypeError:
            continue
        result.extend(items)
    return result


def _driver_is_falkordb_bolt(driver: object, cached_info: ServerInfo | None) -> bool:
    """Whether a driver's cached or pooled server metadata reports FalkorDB."""
    if cached_info is not None and _is_falkordb_server_info(cached_info):
        return True
    for connection in _bolt_pool_connections(driver):
        raw_info = getattr(connection, "server_info", None)
        if raw_info is None:
            continue
        try:
            info = _server_info_from_neo4j(raw_info)
        except (AttributeError, TypeError, ValueError):
            continue
        if _is_falkordb_server_info(info):
            return True
    return False


def _needs_falkordb_bolt_policy(
    *,
    read_only: bool,
    configured_database: str | None,
    database: str | None,
    timeout: float | None,
    tx_metadata: Mapping[str, object] | None,
    bookmarks: Sequence[str] | None,
) -> bool:
    """Whether FalkorDB-over-Bolt detection affects this call's session or options."""
    return bool(
        read_only
        or configured_database is not None
        or database is not None
        or timeout is not None
        or tx_metadata is not None
        or bookmarks is not None
    )


def _kill_bolt_pool_connections(driver: object) -> None:
    """Closes pooled Bolt sockets without sending ``GOODBYE``.

    FalkorDB's 4.x Bolt listener stops accepting new connections after a
    ``GOODBYE`` frame. Killing the pooled connections first makes the vendor
    driver's normal close path find them already closed, so it sends no
    ``GOODBYE``; the driver still clears its pool and closes normally.
    """
    for connection in _bolt_pool_connections(driver):
        kill = getattr(connection, "kill", None)
        if callable(kill):
            try:
                kill()
            except OSError:
                continue
            continue
        socket_obj = getattr(connection, "socket", None)
        close = getattr(socket_obj, "close", None)
        if callable(close):
            try:
                result = close()
            except OSError:
                continue
            if inspect.iscoroutine(result):
                # An async socket wrapper cannot be closed synchronously here; drop the
                # unawaited coroutine and leave the connection to the driver's own close.
                result.close()


def _raw_async_bolt_server_info(session: Any, tx: Any) -> ServerInfo:
    """Reads HELLO metadata cached on a caller-supplied async transaction connection."""
    for owner in (tx, session):
        connection = getattr(owner, "_connection", None)
        if connection is None:
            continue
        raw_info = getattr(connection, "server_info", None)
        metadata = getattr(raw_info, "_metadata", None)
        if isinstance(metadata, Mapping) and isinstance(metadata.get("server"), str):
            return _server_info_from_neo4j(raw_info)
    return ServerInfo()


def _bolt_bridge_result(
    keys: tuple[str, ...],
    records: list[dict[str, Any]],
    *,
    summary: QuerySummary | None = None,
) -> BridgeResult:
    """Packages Bolt records with driver keys, falling back to first-row keys for test doubles."""
    cols = keys if keys else _infer_record_columns(records)
    return BridgeResult(records, columns=cols, summary=summary)


async def _await_if_needed(value: Any) -> Any:
    """Awaits ``value`` when it is awaitable, so sync and async drivers share one path."""
    if inspect.isawaitable(value):
        return await value
    return value


def _build_neo4j_query(
    statement: str,
    *,
    tx_metadata: Mapping[str, Any] | None = None,
    timeout: float | None = None,
) -> Any:
    """Wraps `statement` in `neo4j.Query` when metadata or timeout is supplied."""
    if tx_metadata is None and timeout is None:
        return statement
    try:
        from neo4j import Query as Neo4jDriverQuery
    except ImportError:
        return statement
    kwargs: dict[str, Any] = {}
    if tx_metadata is not None:
        kwargs["metadata"] = dict(tx_metadata)
    if timeout is not None:
        kwargs["timeout"] = float(timeout)
    return Neo4jDriverQuery(cast("LiteralString", statement), **kwargs)


def _neo4j_bookmarks(values: Sequence[str] | None) -> Any:
    """Converts raw bookmark strings into the official driver's ``Bookmarks`` value."""
    if not values:
        return None
    try:
        from neo4j import Bookmarks as Neo4jDriverBookmarks
    except ImportError:
        return list(values)
    return Neo4jDriverBookmarks.from_raw_values(values)


def _is_bolt_timeout_exception(exc: BaseException) -> bool:
    """Returns whether a Neo4j/Memgraph driver error indicates query or lock timeout."""
    code = str(getattr(exc, "code", "") or "").lower()
    msg = str(exc).lower()
    return (
        "timedout" in code
        or "timeout" in code
        or "transaction timeout" in msg
        or "execution timeout" in msg
        or "timed out" in msg
    )


def _is_bolt_read_only_exception(exc: BaseException) -> bool:
    """Returns whether a Neo4j/Memgraph driver error indicates a read-only access violation."""
    code = str(getattr(exc, "code", "") or "").lower()
    msg = str(exc).lower()
    return (
        "accessmode" in code
        or "readonly" in code
        or "writing in read access mode not allowed" in msg
        or "accessor type read and query type write are misaligned" in msg
    )


def _neo4j_read_access_mode() -> Any:
    """Returns ``neo4j.READ_ACCESS`` when ``neo4j`` is importable, else ``'READ'``."""
    try:
        import neo4j

        return getattr(neo4j, "READ_ACCESS", "READ")
    except ImportError:
        return "READ"


def _consume_bolt_result(result: Any) -> None:
    """Consumes a Bolt result so deferred server errors surface before the session closes."""
    consume_fn = getattr(result, "consume", None)
    if callable(consume_fn):
        consume_fn()


async def _consume_bolt_result_async(result: Any) -> None:
    """Consumes an async Bolt result so deferred server errors surface."""
    consume_fn = getattr(result, "consume", None)
    if callable(consume_fn):
        await _await_if_needed(consume_fn())


def _bolt_execute(
    runner: Any,
    statement: str,
    parameters: dict[str, Any] | None,
    *,
    tx_metadata: Mapping[str, Any] | None = None,
    timeout: float | None = None,
    engine: str = "neo4j",
) -> BridgeResult:
    """Runs one Bolt statement through ``runner`` and normalizes its records once."""
    validate_pagination_parameters(statement, parameters, dialect=engine)
    query_arg = _build_neo4j_query(statement, tx_metadata=tx_metadata, timeout=timeout)
    try:
        result = runner(query_arg, _adapt_bolt_parameters(parameters or {}))
        keys = _bolt_result_keys(result)
        records = [_normalize_bolt_record(record) for record in result]
        consume_fn = getattr(result, "consume", None)
        summary = _neo4j_summary_to_voyager(consume_fn()) if callable(consume_fn) else None
        return _bolt_bridge_result(keys, records, summary=summary)
    except Exception as exc:
        if _is_bolt_read_only_exception(exc):
            raise wrap_driver_error(
                exc, code="READ_ONLY_VIOLATION", engine=engine, backend="bridge"
            ) from exc
        if timeout is not None and _is_bolt_timeout_exception(exc):
            raise wrap_driver_error(exc, code="TIMEOUT", engine=engine, backend="bridge") from exc
        raise


async def _bolt_execute_async(
    runner: Any,
    statement: str,
    parameters: dict[str, Any] | None,
    *,
    tx_metadata: Mapping[str, Any] | None = None,
    timeout: float | None = None,
    engine: str = "neo4j",
) -> BridgeResult:
    """Runs one async Bolt statement and normalizes its records once."""
    validate_pagination_parameters(statement, parameters, dialect=engine)
    query_arg = _build_neo4j_query(statement, tx_metadata=tx_metadata, timeout=timeout)
    try:
        result = await runner(query_arg, _adapt_bolt_parameters(parameters or {}))
        keys = _bolt_result_keys(result)
        if hasattr(result, "__aiter__"):
            records = [_normalize_bolt_record(record) async for record in result]
        else:
            raw = await result.data()
            records = [_normalize_bolt_record(r) for r in raw]
        consume_fn = getattr(result, "consume", None)
        summary = (
            _neo4j_summary_to_voyager(await _await_if_needed(consume_fn()))
            if callable(consume_fn)
            else None
        )
        return _bolt_bridge_result(keys, records, summary=summary)
    except Exception as exc:
        if _is_bolt_read_only_exception(exc):
            raise wrap_driver_error(
                exc, code="READ_ONLY_VIOLATION", engine=engine, backend="bridge"
            ) from exc
        if timeout is not None and _is_bolt_timeout_exception(exc):
            raise wrap_driver_error(exc, code="TIMEOUT", engine=engine, backend="bridge") from exc
        raise


async def _discard_async_bolt_session(session: Any) -> None:
    """Cancels and closes a vendor async session after a client-side timeout."""
    cancel_fn = getattr(session, "cancel", None)
    if callable(cancel_fn):
        try:
            cancel_fn()
        except Exception:
            pass
    close_fn = getattr(session, "close", None)
    if callable(close_fn):
        try:
            await _await_if_needed(close_fn())
        except Exception:
            pass


def _bolt_client_timeout_error(exc: BaseException, timeout: float) -> VoyagerError:
    """Builds the coded TIMEOUT error for a client-side FalkorDB-over-Bolt deadline."""
    return wrap_driver_error(
        exc,
        code="TIMEOUT",
        message=f"Query execution timed out after {timeout:g}s on FalkorDB over Bolt",
        engine="falkordb",
        backend="bridge",
    )


def _warn_sync_falkordb_timeout_ignored() -> None:
    """Warns that the synchronous Bolt bridge cannot enforce timeout on FalkorDB over Bolt."""
    emit_driver_option_ignored_warning(
        "timeout",
        "falkordb",
        reason=(
            "FalkorDB over Bolt does not accept wire tx_timeout and the synchronous "
            "Bolt bridge cannot enforce a client-side deadline"
        ),
    )


def _resolve_bolt_engine(engine: str | None = None, dialect: str | None = None) -> str:
    """Resolves `'memgraph'` vs `'neo4j'` from an explicit engine or dialect name."""
    if isinstance(engine, str) and engine.lower() == "memgraph":
        return "memgraph"
    if isinstance(dialect, str) and dialect.lower() == "memgraph":
        return "memgraph"
    return "neo4j"


class Neo4jBoltBridge:
    """Synchronous Neo4j / Memgraph Bolt protocol driver bridge.

    On a read-only FalkorDB connection over Bolt, which ignores Bolt read mode,
    on a read-only Bolt connection whose server product is not positively
    recognised as Neo4j or Memgraph, and on a directly constructed read-only
    transaction, recognized mutating statements are rejected client-side with
    ``READ_ONLY_VIOLATION`` using the same lexical classifier as the native
    driver; identifiers spelled like mutation keywords are also refused.
    Memgraph read-only connections use an explicit read-only transaction for
    auto-commit statements and streams, except on a server detected as FalkorDB
    over Bolt, where no Bolt transaction is opened and auto-commit with the
    client-side read-only check is used whatever the configured engine or read
    mode; recognised Neo4j and Memgraph bridge sessions rely on server-side read
    mode.

    Note:
        The synchronous ``neo4j`` Python driver has no cross-thread query
        cancellation hook. For mid-flight query cancellation across threads,
        use ``backend="native"`` (or ``backend="auto"``) instead of this bridge.
    """

    def __init__(
        self,
        driver: Any,
        database: str | None = None,
        *,
        engine: str | None = None,
        read_only: bool = False,
        query_timeout: float | None = None,
    ) -> None:
        """Initializes Neo4jBoltBridge.

        Args:
            driver: Neo4j driver instance.
            database: Optional target database name.
            engine: Optional Bolt engine name (``'neo4j'`` or ``'memgraph'``).
            read_only: Use ``READ`` access mode on Bolt sessions. On a FalkorDB
                connection over Bolt, which ignores Bolt read mode, on a connection
                whose server product is not positively recognised as Neo4j or
                Memgraph, and on a directly constructed read-only transaction,
                recognized mutating statements are refused client-side with
                ``READ_ONLY_VIOLATION`` using the same lexical classifier as the
                native driver; identifiers spelled like mutation keywords (for
                example ``n.create`` or ``:Set``, including backticked
                spellings) are also refused. Reads still run. Memgraph uses an
                explicit read-only transaction for auto-commit statements and
                streams; recognised Neo4j and Memgraph bridge sessions rely on
                server-side read mode.
            query_timeout: Optional default per-call timeout in seconds (e.g. from URI
                ``?query_timeout=``). Explicit per-call ``timeout`` wins.
        """
        _, clean_qt, _, _ = validate_call_options(timeout=query_timeout)
        self.driver = driver
        self.database = database
        self.engine = _resolve_bolt_engine(engine)
        self.read_only = bool(read_only)
        self.query_timeout: float | None = clean_qt
        self._read_only_policy_cache: tuple[str, bool, str | None] | None = None
        self._server_info_cache: ServerInfo | None = None

    def _engine_name(self) -> str:
        """Returns `'memgraph'` for Memgraph Bolt bridges and `'neo4j'` otherwise."""
        return _resolve_bolt_engine(getattr(self, "engine", None), getattr(self, "dialect", None))

    def _cached_server_info(self) -> ServerInfo:
        """Returns the driver's server info, querying the driver only once."""
        if self._server_info_cache is None:
            self._server_info_cache = self.server_info()
        return self._server_info_cache

    def _is_falkordb_bolt(self) -> bool:
        """Whether the connected peer is FalkorDB over Bolt."""
        return _is_falkordb_server_info(self._cached_server_info())

    def _read_only_policy(self) -> tuple[str, bool, str | None]:
        """Returns the effective engine, client-side check, and server product."""
        engine = self._engine_name()
        if not self.read_only:
            return engine, False, None
        cached = getattr(self, "_read_only_policy_cache", None)
        if cached is not None:
            return cached
        info = self._cached_server_info()
        if engine != "memgraph" and _is_memgraph_server_info(info):
            engine = "memgraph"
        policy = (engine, _bolt_read_only_client_check(info), info.product)
        self._read_only_policy_cache = policy
        return policy

    def _bolt_option_policy(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        engine: str | None = None,
    ) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
        effective_timeout = timeout if timeout is not None else self.query_timeout
        if engine is None:
            engine = self._engine_name()
        if engine == "memgraph":
            return apply_bridge_options(
                engine,
                supported=frozenset({"timeout", "tx_metadata"}),
                database=database,
                timeout=effective_timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
                fixed_database="memgraph",
            )
        return apply_bridge_options(
            engine,
            supported=frozenset({"database", "timeout", "tx_metadata", "bookmarks"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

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
        """Executes a Cypher statement over Neo4j Bolt session.

        On FalkorDB over Bolt the vendor query/session receives no RUN extras
        (database, timeout, metadata, bookmarks, or read mode) because FalkorDB
        4.x serves non-empty extra maps from separate server state. When
        configured with ``engine="memgraph"``, Memgraph option validation still
        rejects per-call ``bookmarks`` and any ``database`` other than
        ``memgraph`` with ``UNSUPPORTED_OPTION`` before the remaining options are
        dropped. The synchronous vendor driver has no safe client-side per-call
        timeout hook over Bolt, so ``timeout`` is ignored with a
        ``DRIVER_OPTION_IGNORED`` warning on this path.
        """
        engine, client_side_check, product = self._read_only_policy()
        _reject_bolt_read_only_mutation(
            statement, client_side_check=client_side_check, product=product
        )
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            engine=engine,
        )
        is_falkordb = (
            self._is_falkordb_bolt()
            if _needs_falkordb_bolt_policy(
                read_only=self.read_only,
                configured_database=self.database,
                database=db,
                timeout=to,
                tx_metadata=meta,
                bookmarks=bms,
            )
            else False
        )
        if is_falkordb:
            if to is not None:
                _warn_sync_falkordb_timeout_ignored()
            db, to, meta, bms = None, None, None, None
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db and not is_falkordb:
            session_kwargs["database"] = effective_db
        if self.read_only and not is_falkordb:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None and not is_falkordb:
            session_kwargs["bookmarks"] = bms_config
        with self.driver.session(**session_kwargs) as session:
            if self.read_only and engine == "memgraph" and not is_falkordb:
                # Memgraph ignores mode="r" on auto-commit RUN; explicit BEGIN enforces it.
                with session.begin_transaction(
                    **({} if to is None else {"timeout": float(to)})
                ) as tx:
                    res = _bolt_execute(
                        tx.run,
                        statement,
                        parameters,
                        tx_metadata=meta,
                        timeout=to,
                        engine=engine,
                    )
                    tx.commit()
                    return res
            return _bolt_execute(
                session.run,
                statement,
                parameters,
                tx_metadata=meta,
                timeout=to,
                engine=engine,
            )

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
    ) -> GeneratorBridgeStream:
        """Opens a pull-based server-side Bolt stream over a leased driver session.

        Trailing ``ResultSummary`` metrics and notifications are attached to
        ``stream.summary`` once the stream is exhausted or closed. On Neo4j,
        ``timeout`` bounds the server-side transaction lifetime of the stream.
        On FalkorDB over Bolt no RUN extras are sent, so ``database``, ``timeout``,
        ``tx_metadata``, ``bookmarks`` and read mode are not forwarded (with
        ``engine="memgraph"``, Memgraph option validation rejects per-call
        ``bookmarks`` and any ``database`` other than ``memgraph`` with
        ``UNSUPPORTED_OPTION`` before the remaining options are dropped); a
        supplied ``timeout`` is ignored with a ``DRIVER_OPTION_IGNORED`` warning.
        """
        engine, client_side_check, product = self._read_only_policy()
        validate_pagination_parameters(statement, parameters, dialect=engine)
        _reject_bolt_read_only_mutation(
            statement, client_side_check=client_side_check, product=product
        )
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            engine=engine,
        )
        is_falkordb = (
            self._is_falkordb_bolt()
            if _needs_falkordb_bolt_policy(
                read_only=self.read_only,
                configured_database=self.database,
                database=db,
                timeout=to,
                tx_metadata=meta,
                bookmarks=bms,
            )
            else False
        )
        if is_falkordb:
            if to is not None:
                _warn_sync_falkordb_timeout_ignored()
            db, to, meta, bms = None, None, None, None
        fetch_size = max(1, int(fetch_size))
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db and not is_falkordb:
            session_kwargs["database"] = effective_db
        if self.read_only and not is_falkordb:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None and not is_falkordb:
            session_kwargs["bookmarks"] = bms_config
        session = self.driver.session(fetch_size=fetch_size, **session_kwargs)
        query_arg = _build_neo4j_query(statement, tx_metadata=meta, timeout=to)
        read_only_tx = None
        if self.read_only and engine == "memgraph" and not is_falkordb:
            # Memgraph ignores mode="r" on auto-commit RUN; explicit BEGIN enforces it.
            begin_kwargs = {} if to is None else {"timeout": float(to)}
            try:
                read_only_tx = session.begin_transaction(**begin_kwargs)
                result = read_only_tx.run(query_arg, _adapt_bolt_parameters(parameters or {}))
            except BaseException as exc:
                if read_only_tx is not None:
                    try:
                        read_only_tx.rollback()
                    except Exception:
                        pass
                session.close()
                if _is_bolt_read_only_exception(exc):
                    raise wrap_driver_error(
                        exc, code="READ_ONLY_VIOLATION", engine=engine, backend="bridge"
                    ) from exc
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise
        else:
            try:
                result = session.run(query_arg, _adapt_bolt_parameters(parameters or {}))
            except BaseException as exc:
                session.close()
                if _is_bolt_read_only_exception(exc):
                    raise wrap_driver_error(
                        exc, code="READ_ONLY_VIOLATION", engine=engine, backend="bridge"
                    ) from exc
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise

        columns = _bolt_result_keys(result)
        finished_ok = [False]
        consumed_summary = [False]

        def _capture_summary() -> None:
            if consumed_summary[0]:
                return
            consumed_summary[0] = True
            consume_fn = getattr(result, "consume", None)
            if callable(consume_fn):
                stream_obj._set_summary(_neo4j_summary_to_voyager(consume_fn()))

        def _finish_read_only_tx(commit: bool) -> None:
            if read_only_tx is None or finished_ok[0]:
                return
            finished_ok[0] = True
            try:
                if commit:
                    read_only_tx.commit()
                else:
                    read_only_tx.rollback()
            except Exception:
                pass

        def _chunks() -> Any:
            buffer: list[dict[str, Any]] = []
            try:
                for record in result:
                    buffer.append(_normalize_bolt_record(record))
                    if len(buffer) >= fetch_size:
                        yield BridgeStreamChunk(buffer, columns=columns)
                        buffer = []
                if buffer:
                    yield BridgeStreamChunk(buffer, columns=columns)
                _capture_summary()
                _finish_read_only_tx(True)
            except Exception as exc:
                _finish_read_only_tx(False)
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise

        def _close() -> None:
            try:
                _capture_summary()
                _finish_read_only_tx(True)
            finally:
                session.close()

        stream_obj = GeneratorBridgeStream(
            _chunks(),
            columns=columns,
            is_server_streaming=True,
            close_callback=_close,
        )
        return stream_obj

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
        """Executes bulk batch ingestion over Bolt protocol.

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
        is_falkordb = self._is_falkordb_bolt() if self.database is not None else False
        session_kwargs: dict[str, object] = (
            {"database": self.database} if self.database and not is_falkordb else {}
        )
        if self.read_only and not is_falkordb:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()

        with self.driver.session(**session_kwargs) as session:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    batch_data = b.get("batch", [])
                    total_records += len(batch_data)
                    _consume_bolt_result(session.run(statement, _adapt_bolt_parameters(b)))
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    batch_data = batch_item.parameters.get("batch", [])
                    total_records += len(batch_data)
                    _consume_bolt_result(
                        session.run(
                            batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
                        )
                    )

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    def ping(self) -> bool:
        """Pings Neo4j connection to verify liveness."""
        if hasattr(self.driver, "verify_connectivity"):
            try:
                self.driver.verify_connectivity()
                return True
            except Exception:
                return False
        try:
            self.execute("RETURN 1")
            return True
        except Exception:
            return False

    def server_info(self) -> ServerInfo:
        """Returns server product, version, and Bolt protocol metadata."""
        get_info = getattr(self.driver, "get_server_info", None)
        if callable(get_info):
            return _server_info_from_neo4j(get_info())
        return ServerInfo()

    def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> Neo4jBoltTransaction:
        """Begins an explicit Bolt transaction and leases one driver session.

        Raises ``UNSUPPORTED_FEATURE`` when the server is FalkorDB over Bolt,
        because its Bolt listener does not honour ``ROLLBACK``.
        """
        if self._is_falkordb_bolt():
            raise _falkordb_bolt_transaction_error()
        engine, client_side_check, _product = self._read_only_policy()
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            engine=engine,
        )
        effective_db = db if db is not None else self.database
        return Neo4jBoltTransaction(
            self.driver,
            effective_db,
            engine=engine,
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
            read_only=self.read_only,
            falkordb_read_only=client_side_check,
            _server_enforced_read_only=self.read_only and not client_side_check,
        )

    def close(self) -> None:
        """Closes the underlying driver.

        On a FalkorDB-over-Bolt server the pooled connections are killed before
        the vendor driver closes, so the 4.x Bolt listener does not receive a
        ``GOODBYE`` frame that stops it accepting new connections.
        """
        if hasattr(self.driver, "close"):
            if _driver_is_falkordb_bolt(self.driver, self._server_info_cache):
                _kill_bolt_pool_connections(self.driver)
            self.driver.close()


class Neo4jBoltTransaction:
    """Explicit Bolt transaction holding one Neo4j/Memgraph driver session.

    Construction raises ``UNSUPPORTED_FEATURE`` for FalkorDB over Bolt, whose
    Bolt listener does not honour ``ROLLBACK``.
    """

    _savepoint_error_message = (
        "Neo4j/Memgraph Bolt transactions do not support savepoints; "
        "use Apache AGE/PostgreSQL for real savepoints"
    )

    def __init__(
        self,
        driver: Any,
        database: str | None = None,
        *,
        engine: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        read_only: bool = False,
        falkordb_read_only: bool = False,
        _server_enforced_read_only: bool = False,
    ) -> None:
        info = _driver_server_info(driver)
        if _is_falkordb_server_info(info):
            raise _falkordb_bolt_transaction_error()
        self._engine = _resolve_bolt_engine(engine)
        self._database = database
        self._timeout = timeout
        client_side_check = bool(falkordb_read_only)
        product: str | None = info.product
        if read_only or client_side_check:
            if read_only and self._engine != "memgraph" and _is_memgraph_server_info(info):
                self._engine = "memgraph"
            if read_only:
                if _server_enforced_read_only:
                    client_side_check = client_side_check or _bolt_read_only_client_check(info)
                else:
                    # A directly constructed wrapper is caller-supplied, so the client
                    # check always runs even when the server reports Neo4j or Memgraph.
                    client_side_check = True
        self._bolt_read_only = client_side_check
        self._read_only_product = product
        session_kwargs: dict[str, Any] = {}
        if database:
            session_kwargs["database"] = database
        if read_only:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()
        bms_config = _neo4j_bookmarks(bookmarks)
        if bms_config is not None:
            session_kwargs["bookmarks"] = bms_config
        self._session = driver.session(**session_kwargs)
        self._state = "ACTIVE"
        self._open_stream = False
        self._active_stream: Any = None
        begin_kwargs: dict[str, Any] = {}
        if tx_metadata is not None:
            begin_kwargs["metadata"] = dict(tx_metadata)
        if timeout is not None:
            begin_kwargs["timeout"] = float(timeout)
        try:
            self._tx = self._session.begin_transaction(**begin_kwargs)
        except Exception as exc:
            self._session.close()
            self._state = "ROLLED_BACK"
            if timeout is not None and _is_bolt_timeout_exception(exc):
                raise wrap_driver_error(
                    exc, code="TIMEOUT", engine=self._engine, backend="bridge"
                ) from exc
            raise

    def _engine_name(self) -> str:
        """Returns `'memgraph'` for Memgraph transactions and `'neo4j'` otherwise."""
        return _resolve_bolt_engine(getattr(self, "_engine", None), getattr(self, "_dialect", None))

    @property
    def state(self) -> str:
        """Returns the lifecycle state ('ACTIVE', 'FAILED', 'COMMITTED', 'ROLLED_BACK')."""
        return self._state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction accepts statements."""
        if self._state != "ACTIVE":
            return False
        closed = getattr(self._tx, "closed", None)
        if callable(closed):
            try:
                return not bool(closed())
            except Exception:
                return True
        return True

    @property
    def supports_savepoints(self) -> bool:
        """Bolt transactions (Neo4j/Memgraph) have no savepoints."""
        return False

    def _mark_failed(self) -> None:
        """Marks the transaction aborted after a statement/driver error."""
        self._state = "FAILED"

    def _close_session(self) -> None:
        """Closes the leased driver session without masking the active error."""
        try:
            self._session.close()
        except Exception:
            pass

    def _ensure_no_open_stream(self) -> None:
        """Fails fast when a stream is open on this transaction."""
        if self._open_stream:
            raise _transaction_error(
                "an active stream is open on this transaction; close or exhaust it first",
                engine=self._engine_name(),
            )

    def _clear_open_stream(self) -> None:
        """Clears the open-stream fail-fast flag."""
        self._open_stream = False
        self._active_stream = None

    def _reject_statement_options(
        self,
        *,
        database: str | None,
        timeout: float | None,
        tx_metadata: Mapping[str, Any] | None,
        bookmarks: Sequence[str] | None,
    ) -> None:
        """Warns or errors for options a Bolt transaction cannot apply per statement."""
        if database is not None and database == self._database:
            database = None
        if timeout is not None and timeout == self._timeout:
            timeout = None
        apply_bridge_options(
            self._engine_name(),
            supported=frozenset(),
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            in_transaction=True,
            fixed_database=self._database,
        )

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
    ) -> GeneratorBridgeStream:
        """Opens a pull-based stream on the transaction's driver transaction.

        Args:
            statement: Cypher statement.
            parameters: Query parameters.
            fetch_size: Maximum records pulled per batch.
            database: Optional target database override for the stream.
            timeout: Optional timeout in seconds for opening and pulling chunks.
            tx_metadata: Optional metadata dictionary for the stream.
            bookmarks: Optional causal bookmarks waited upon before streaming.

        Returns:
            A server-streaming bridge stream yielding record dictionaries.
        """
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute query on inactive transaction", engine=self._engine_name()
            )
        self._ensure_no_open_stream()
        _reject_bolt_read_only_mutation(
            statement,
            client_side_check=self._bolt_read_only,
            product=self._read_only_product,
        )
        validate_pagination_parameters(statement, parameters, dialect=self._engine_name())
        self._reject_statement_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        fetch_size = max(1, int(fetch_size))
        try:
            result = self._tx.run(statement, _adapt_bolt_parameters(parameters or {}))
        except BaseException:
            self._mark_failed()
            raise
        columns = _bolt_result_keys(result)
        consumed_summary = [False]

        def _capture_summary() -> None:
            if consumed_summary[0]:
                return
            consumed_summary[0] = True
            consume_fn = getattr(result, "consume", None)
            if callable(consume_fn):
                stream._set_summary(_neo4j_summary_to_voyager(consume_fn()))

        def _chunks() -> Any:
            buffer: list[dict[str, Any]] = []
            for record in result:
                buffer.append(_normalize_bolt_record(record))
                if len(buffer) >= fetch_size:
                    yield BridgeStreamChunk(buffer, columns=columns)
                    buffer = []
            if buffer:
                yield BridgeStreamChunk(buffer, columns=columns)
            _capture_summary()

        def _close() -> None:
            try:
                _capture_summary()
            finally:
                self._clear_open_stream()

        self._open_stream = True
        stream = GeneratorBridgeStream(
            _chunks(),
            columns=columns,
            is_server_streaming=True,
            close_callback=_close,
            gc_callback=self._clear_open_stream,
        )
        self._active_stream = stream
        return stream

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
        """Runs a Cypher statement inside the transaction."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute query on inactive transaction", engine=self._engine_name()
            )
        self._ensure_no_open_stream()
        validate_pagination_parameters(statement, parameters, dialect=self._engine_name())
        self._reject_statement_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        engine = self._engine_name()
        _reject_bolt_read_only_mutation(
            statement,
            client_side_check=self._bolt_read_only,
            product=self._read_only_product,
        )
        try:
            return _bolt_execute(self._tx.run, statement, parameters, engine=engine)
        except BaseException:
            self._mark_failed()
            raise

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
        """Runs a Cypher statement and returns a canonical Apache Arrow Table."""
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
        """Runs a Cypher statement and returns a Polars DataFrame."""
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
        """Runs a bulk plan on the transaction's driver transaction."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute bulk plan on inactive transaction", engine=self._engine_name()
            )
        self._ensure_no_open_stream()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0

        try:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    _reject_bolt_read_only_mutation(
                        statement,
                        client_side_check=self._bolt_read_only,
                        product=self._read_only_product,
                    )
                    total_records += len(b.get("batch", []))
                    _consume_bolt_result(self._tx.run(statement, _adapt_bolt_parameters(b)))
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    _reject_bolt_read_only_mutation(
                        batch_item.statement,
                        client_side_check=self._bolt_read_only,
                        product=self._read_only_product,
                    )
                    total_batches += 1
                    total_records += len(batch_item.parameters.get("batch", []))
                    _consume_bolt_result(
                        self._tx.run(
                            batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
                        )
                    )
        except ReadOnlyViolation:
            raise
        except BaseException:
            self._mark_failed()
            raise

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    def commit(self) -> None:
        """Commits the Bolt transaction and closes the driver session."""
        self._ensure_no_open_stream()
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot commit inactive transaction", engine=self._engine_name()
            )
        try:
            self._tx.commit()
            self._state = "COMMITTED"
        except BaseException:
            self._mark_failed()
            raise
        finally:
            self._close_session()

    def rollback(self) -> None:
        """Rolls the Bolt transaction back and closes the driver session."""
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error(
                "Cannot rollback inactive transaction", engine=self._engine_name()
            )
        stream = self._active_stream
        self._active_stream = None
        if stream is not None:
            try:
                stream.close()
            except Exception:
                pass
        self._open_stream = False
        try:
            self._tx.rollback()
            self._state = "ROLLED_BACK"
        except BaseException:
            self._mark_failed()
            raise
        finally:
            self._close_session()

    def savepoint(self, name: str) -> None:
        """Raises because Bolt engines do not support savepoints."""
        raise _transaction_error(
            "Neo4j/Memgraph Bolt transactions do not support savepoints; "
            "use Apache AGE/PostgreSQL for real savepoints",
            engine=self._engine_name(),
        )

    def rollback_to_savepoint(self, name: str) -> None:
        """Raises because Bolt engines do not support savepoints."""
        raise _transaction_error(
            "Neo4j/Memgraph Bolt transactions do not support savepoints; "
            "use Apache AGE/PostgreSQL for real savepoints",
            engine=self._engine_name(),
        )

    def release_savepoint(self, name: str) -> None:
        """Raises because Bolt engines do not support savepoints."""
        raise _transaction_error(
            "Neo4j/Memgraph Bolt transactions do not support savepoints; "
            "use Apache AGE/PostgreSQL for real savepoints",
            engine=self._engine_name(),
        )


class AsyncNeo4jBoltBridge:
    """Asynchronous Neo4j / Memgraph Bolt protocol driver bridge.

    On a read-only FalkorDB connection over Bolt, which ignores Bolt read mode,
    on a read-only Bolt connection whose server product is not positively
    recognised as Neo4j or Memgraph, and on a directly constructed read-only
    transaction, recognized mutating statements are rejected client-side with
    ``READ_ONLY_VIOLATION`` using the same lexical classifier as the native
    driver; identifiers spelled like mutation keywords are also refused.
    Memgraph read-only connections use an explicit read-only transaction for
    auto-commit statements and streams, except on a server detected as FalkorDB
    over Bolt, where no Bolt transaction is opened and auto-commit with the
    client-side read-only check is used whatever the configured engine or read
    mode; recognised Neo4j and Memgraph bridge sessions rely on server-side read
    mode.
    """

    def __init__(
        self,
        driver: Any,
        database: str | None = None,
        *,
        engine: str | None = None,
        read_only: bool = False,
        query_timeout: float | None = None,
    ) -> None:
        """Initializes AsyncNeo4jBoltBridge.

        Args:
            driver: Async Neo4j driver instance.
            database: Optional target database name.
            engine: Optional Bolt engine name (``'neo4j'`` or ``'memgraph'``).
            read_only: Use ``READ`` access mode on async Bolt sessions. On a
                FalkorDB connection over Bolt, which ignores Bolt read mode, on a
                connection whose server product is not positively recognised as
                Neo4j or Memgraph, and on a directly constructed read-only
                transaction, recognized mutating statements are refused
                client-side with ``READ_ONLY_VIOLATION`` using the same lexical
                classifier as the native driver; identifiers spelled like mutation
                keywords (for example ``n.create`` or ``:Set``, including
                backticked spellings) are also refused. Reads still run. Memgraph
                uses an explicit read-only transaction for auto-commit statements
                and streams; recognised Neo4j and Memgraph bridge sessions rely on
                server-side read mode.
            query_timeout: Optional default per-call timeout in seconds (e.g. from URI
                ``?query_timeout=``). Explicit per-call ``timeout`` wins.
        """
        _, clean_qt, _, _ = validate_call_options(timeout=query_timeout)
        self.driver = driver
        self.database = database
        self.engine = _resolve_bolt_engine(engine)
        self.read_only = bool(read_only)
        self.query_timeout: float | None = clean_qt
        self._read_only_policy_cache: tuple[str, bool, str | None] | None = None
        self._server_info_cache: ServerInfo | None = None

    def _engine_name(self) -> str:
        """Returns `'memgraph'` for Memgraph Bolt bridges and `'neo4j'` otherwise."""
        return _resolve_bolt_engine(getattr(self, "engine", None), getattr(self, "dialect", None))

    async def _cached_server_info(self) -> ServerInfo:
        """Returns the driver's server info, querying the driver only once."""
        if self._server_info_cache is None:
            self._server_info_cache = await self.server_info()
        return self._server_info_cache

    async def _is_falkordb_bolt(self) -> bool:
        """Whether the connected peer is FalkorDB over Bolt."""
        return _is_falkordb_server_info(await self._cached_server_info())

    async def _read_only_policy(self) -> tuple[str, bool, str | None]:
        """Returns the effective engine, client-side check, and server product."""
        engine = self._engine_name()
        if not self.read_only:
            return engine, False, None
        cached = getattr(self, "_read_only_policy_cache", None)
        if cached is not None:
            return cached
        info = await self._cached_server_info()
        if engine != "memgraph" and _is_memgraph_server_info(info):
            engine = "memgraph"
        policy = (engine, _bolt_read_only_client_check(info), info.product)
        self._read_only_policy_cache = policy
        return policy

    def _bolt_option_policy(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        engine: str | None = None,
    ) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
        effective_timeout = timeout if timeout is not None else self.query_timeout
        if engine is None:
            engine = self._engine_name()
        if engine == "memgraph":
            return apply_bridge_options(
                engine,
                supported=frozenset({"timeout", "tx_metadata"}),
                database=database,
                timeout=effective_timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
                fixed_database="memgraph",
            )
        return apply_bridge_options(
            engine,
            supported=frozenset({"database", "timeout", "tx_metadata", "bookmarks"}),
            database=database,
            timeout=effective_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )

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
        """Asynchronously executes Cypher statement over async Bolt session.

        On FalkorDB over Bolt the vendor query/session receives no RUN extras
        (database, timeout, metadata, bookmarks, or read mode) because FalkorDB
        4.x serves non-empty extra maps from separate server state. When
        configured with ``engine="memgraph"``, Memgraph option validation still
        rejects per-call ``bookmarks`` and any ``database`` other than
        ``memgraph`` with ``UNSUPPORTED_OPTION`` before the remaining options are
        dropped. A per-call ``timeout`` is enforced client-side with
        ``asyncio.wait_for`` and raises ``TIMEOUT`` after cancelling and
        discarding the vendor session.
        """
        engine, client_side_check, product = await self._read_only_policy()
        _reject_bolt_read_only_mutation(
            statement, client_side_check=client_side_check, product=product
        )
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            engine=engine,
        )
        is_falkordb = (
            await self._is_falkordb_bolt()
            if _needs_falkordb_bolt_policy(
                read_only=self.read_only,
                configured_database=self.database,
                database=db,
                timeout=to,
                tx_metadata=meta,
                bookmarks=bms,
            )
            else False
        )
        requested_timeout = to
        if is_falkordb:
            db, to, meta, bms = None, None, None, None
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db and not is_falkordb:
            session_kwargs["database"] = effective_db
        if self.read_only and not is_falkordb:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None and not is_falkordb:
            session_kwargs["bookmarks"] = bms_config
        async with self.driver.session(**session_kwargs) as session:
            if self.read_only and engine == "memgraph" and not is_falkordb:
                async with await session.begin_transaction(
                    **({} if to is None else {"timeout": float(to)})
                ) as tx:
                    res = await _bolt_execute_async(
                        tx.run,
                        statement,
                        parameters,
                        tx_metadata=meta,
                        timeout=to,
                        engine=engine,
                    )
                    await tx.commit()
                    return res
            if is_falkordb and requested_timeout is not None:
                try:
                    return await asyncio.wait_for(
                        _bolt_execute_async(
                            session.run,
                            statement,
                            parameters,
                            tx_metadata=meta,
                            timeout=to,
                            engine=engine,
                        ),
                        timeout=requested_timeout,
                    )
                except TimeoutError as exc:
                    await _discard_async_bolt_session(session)
                    raise _bolt_client_timeout_error(exc, requested_timeout) from exc
            return await _bolt_execute_async(
                session.run,
                statement,
                parameters,
                tx_metadata=meta,
                timeout=to,
                engine=engine,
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
    ) -> AsyncBridgeStream:
        """Opens a pull-based server-side Bolt stream on an async driver session.

        Trailing ``ResultSummary`` metrics and notifications are attached to
        ``stream.summary`` once exhausted or closed. On FalkorDB over Bolt no RUN
        extras are sent, so ``database``, ``timeout``, ``tx_metadata``,
        ``bookmarks`` and read mode are not forwarded (with ``engine="memgraph"``,
        Memgraph option validation rejects per-call ``bookmarks`` and any
        ``database`` other than ``memgraph`` with ``UNSUPPORTED_OPTION`` before
        the remaining options are dropped); a supplied ``timeout`` bounds opening
        the stream and each chunk pull client-side and raises ``TIMEOUT`` after
        cancelling and discarding the vendor session.
        """
        engine, client_side_check, product = await self._read_only_policy()
        validate_pagination_parameters(statement, parameters, dialect=engine)
        _reject_bolt_read_only_mutation(
            statement, client_side_check=client_side_check, product=product
        )
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            engine=engine,
        )
        is_falkordb = (
            await self._is_falkordb_bolt()
            if _needs_falkordb_bolt_policy(
                read_only=self.read_only,
                configured_database=self.database,
                database=db,
                timeout=to,
                tx_metadata=meta,
                bookmarks=bms,
            )
            else False
        )
        requested_timeout = to
        if is_falkordb:
            db, to, meta, bms = None, None, None, None
        fetch_size = max(1, int(fetch_size))
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db and not is_falkordb:
            session_kwargs["database"] = effective_db
        if self.read_only and not is_falkordb:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None and not is_falkordb:
            session_kwargs["bookmarks"] = bms_config
        session = self.driver.session(fetch_size=fetch_size, **session_kwargs)
        query_arg = _build_neo4j_query(statement, tx_metadata=meta, timeout=to)
        read_only_tx = None
        if self.read_only and engine == "memgraph" and not is_falkordb:
            begin_kwargs = {} if to is None else {"timeout": float(to)}
            try:
                read_only_tx = await _await_if_needed(session.begin_transaction(**begin_kwargs))
                result = await _await_if_needed(
                    read_only_tx.run(query_arg, _adapt_bolt_parameters(parameters or {}))
                )
                keys = await _await_if_needed(result.keys()) if hasattr(result, "keys") else ()
            except BaseException as exc:
                if read_only_tx is not None:
                    try:
                        await _await_if_needed(read_only_tx.rollback())
                    except Exception:
                        pass
                await _await_if_needed(session.close())
                if _is_bolt_read_only_exception(exc):
                    raise wrap_driver_error(
                        exc, code="READ_ONLY_VIOLATION", engine=engine, backend="bridge"
                    ) from exc
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise
        else:

            async def _open_result() -> tuple[Any, Any]:
                open_result = await _await_if_needed(
                    session.run(query_arg, _adapt_bolt_parameters(parameters or {}))
                )
                open_keys = (
                    await _await_if_needed(open_result.keys())
                    if hasattr(open_result, "keys")
                    else ()
                )
                return open_result, open_keys

            try:
                if is_falkordb and requested_timeout is not None:
                    result, keys = await asyncio.wait_for(_open_result(), timeout=requested_timeout)
                else:
                    result, keys = await _open_result()
            except BaseException as exc:
                if is_falkordb and requested_timeout is not None and isinstance(exc, TimeoutError):
                    await _discard_async_bolt_session(session)
                    raise _bolt_client_timeout_error(exc, requested_timeout) from exc
                await _await_if_needed(session.close())
                if _is_bolt_read_only_exception(exc):
                    raise wrap_driver_error(
                        exc, code="READ_ONLY_VIOLATION", engine=engine, backend="bridge"
                    ) from exc
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise

        columns = tuple(str(key) for key in keys)
        finished_ok = [False]
        consumed_summary = [False]
        discarded = [False]

        async def _finish_read_only_tx(commit: bool) -> None:
            if read_only_tx is None or finished_ok[0]:
                return
            finished_ok[0] = True
            try:
                if commit:
                    await _await_if_needed(read_only_tx.commit())
                else:
                    await _await_if_needed(read_only_tx.rollback())
            except Exception:
                pass

        async def _capture_summary() -> None:
            if consumed_summary[0]:
                return
            consumed_summary[0] = True
            consume_fn = getattr(result, "consume", None)
            if callable(consume_fn):
                summary_raw = await _await_if_needed(consume_fn())
                stream_obj._set_summary(_neo4j_summary_to_voyager(summary_raw))

        raw_iterator = result.__aiter__() if hasattr(result, "__aiter__") else None
        record_list: list[Any] | None = None
        record_index = 0

        async def _next_raw_record() -> tuple[bool, Any]:
            nonlocal record_list, record_index
            if raw_iterator is not None:
                try:
                    return True, await raw_iterator.__anext__()
                except StopAsyncIteration:
                    return False, None
            if record_list is None:
                record_list = list(await _await_if_needed(result.data()))
            if record_index >= len(record_list):
                return False, None
            item = record_list[record_index]
            record_index += 1
            return True, item

        async def _fill_chunk() -> list[dict[str, Any]]:
            buffer: list[dict[str, Any]] = []
            while len(buffer) < fetch_size:
                found, raw_record = await _next_raw_record()
                if not found:
                    break
                buffer.append(_normalize_bolt_record(raw_record))
            return buffer

        async def _chunks() -> Any:
            try:
                while True:
                    if is_falkordb and requested_timeout is not None:
                        try:
                            buffer = await asyncio.wait_for(
                                _fill_chunk(), timeout=requested_timeout
                            )
                        except TimeoutError as exc:
                            discarded[0] = True
                            await _discard_async_bolt_session(session)
                            raise _bolt_client_timeout_error(exc, requested_timeout) from exc
                    else:
                        buffer = await _fill_chunk()
                    if not buffer:
                        break
                    yield BridgeStreamChunk(buffer, columns=columns)
                await _capture_summary()
                await _finish_read_only_tx(True)
            except Exception as exc:
                await _finish_read_only_tx(False)
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise

        async def _close() -> None:
            try:
                if not discarded[0]:
                    await _capture_summary()
                    await _finish_read_only_tx(True)
            finally:
                if not discarded[0]:
                    await _await_if_needed(session.close())

        stream_obj = AsyncBridgeStream(
            _chunks(),
            columns=columns,
            is_server_streaming=True,
            close_callback=_close,
        )
        return stream_obj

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
        """Asynchronously executes Cypher statement returning a canonical Apache Arrow Table."""
        return records_to_arrow(
            await self.execute(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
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
        """Asynchronously executes Cypher statement returning Polars DataFrame."""
        return arrow_table_to_polars(
            await self.execute_to_arrow(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
        )

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Asynchronously executes bulk ingestion plan over Bolt.

        Args:
            plan_or_statement: BulkIngestionPlan or statement.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult metrics.
        """
        if self.read_only:
            raise _bulk_read_only_error()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0
        is_falkordb = await self._is_falkordb_bolt() if self.database is not None else False
        session_kwargs: dict[str, object] = (
            {"database": self.database} if self.database and not is_falkordb else {}
        )
        if self.read_only and not is_falkordb:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()

        async with self.driver.session(**session_kwargs) as session:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    batch_data = b.get("batch", [])
                    total_records += len(batch_data)
                    await _consume_bolt_result_async(
                        await session.run(statement, _adapt_bolt_parameters(b))
                    )
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    batch_data = batch_item.parameters.get("batch", [])
                    total_records += len(batch_data)
                    await _consume_bolt_result_async(
                        await session.run(
                            batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
                        )
                    )

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    async def ping(self) -> bool:
        """Pings Neo4j connection asynchronously to verify liveness."""
        if hasattr(self.driver, "verify_connectivity"):
            try:
                res = self.driver.verify_connectivity()
                if hasattr(res, "__await__"):
                    await res
                return True
            except Exception:
                return False
        try:
            await self.execute("RETURN 1")
            return True
        except Exception:
            return False

    async def server_info(self) -> ServerInfo:
        """Asynchronously returns server product, version, and Bolt protocol metadata."""
        get_info = getattr(self.driver, "get_server_info", None)
        if callable(get_info):
            return _server_info_from_neo4j(await _await_if_needed(get_info()))
        return ServerInfo()

    async def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> AsyncNeo4jBoltTransaction:
        """Begins an explicit async Bolt transaction and leases one driver session.

        Raises ``UNSUPPORTED_FEATURE`` when the server is FalkorDB over Bolt,
        because its Bolt listener does not honour ``ROLLBACK``.
        """
        if await self._is_falkordb_bolt():
            raise _falkordb_bolt_transaction_error()
        engine, client_side_check, product = await self._read_only_policy()
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            engine=engine,
        )
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db:
            session_kwargs["database"] = effective_db
        if self.read_only:
            session_kwargs["default_access_mode"] = _neo4j_read_access_mode()
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None:
            session_kwargs["bookmarks"] = bms_config
        session = self.driver.session(**session_kwargs)
        begin_kwargs: dict[str, Any] = {}
        if meta is not None:
            begin_kwargs["metadata"] = dict(meta)
        if to is not None:
            begin_kwargs["timeout"] = float(to)
        try:
            tx = await session.begin_transaction(**begin_kwargs)
        except Exception as exc:
            await session.close()
            if to is not None and _is_bolt_timeout_exception(exc):
                raise wrap_driver_error(
                    exc, code="TIMEOUT", engine=self._engine_name(), backend="bridge"
                ) from exc
            raise
        return AsyncNeo4jBoltTransaction(
            session,
            tx,
            engine=engine,
            database=effective_db,
            timeout=to,
            falkordb_read_only=client_side_check,
            server_product=product,
        )

    async def close(self) -> None:
        """Closes the underlying async driver.

        On a FalkorDB-over-Bolt server the pooled connections are killed before
        the vendor driver closes, so the 4.x Bolt listener does not receive a
        ``GOODBYE`` frame that stops it accepting new connections.
        """
        if hasattr(self.driver, "close"):
            if _driver_is_falkordb_bolt(self.driver, self._server_info_cache):
                _kill_bolt_pool_connections(self.driver)
            if inspect.iscoroutinefunction(self.driver.close):
                await self.driver.close()
            else:
                self.driver.close()


class AsyncNeo4jBoltTransaction:
    """Explicit async Bolt transaction holding one driver session.

    Construction raises ``UNSUPPORTED_FEATURE`` for FalkorDB over Bolt when the
    product is supplied through ``server_product``, read synchronously from the
    driver, or present in the caller-supplied raw transaction's connection
    metadata, because its Bolt listener does not honour ``ROLLBACK``. A directly
    constructed wrapper receives a raw transaction the caller may already have
    opened with Bolt ``BEGIN``; the construction refusal does not undo that
    caller-sent ``BEGIN``. When the product can only be read asynchronously from
    the driver, the wrapper refuses before its first statement, ``commit()`` or
    ``rollback()``.
    """

    _savepoint_error_message = (
        "Neo4j/Memgraph Bolt transactions do not support savepoints; "
        "use Apache AGE/PostgreSQL for real savepoints"
    )

    def __init__(
        self,
        session: Any,
        tx: Any,
        *,
        engine: str | None = None,
        database: str | None = None,
        timeout: float | None = None,
        read_only: bool = False,
        falkordb_read_only: bool = False,
        driver: Any = None,
        server_product: str | None = None,
    ) -> None:
        """Initializes the transaction wrapper.

        Args:
            session: Async neo4j driver session.
            tx: Async neo4j transaction.
            engine: Optional Bolt engine name (``'neo4j'`` or ``'memgraph'``).
            database: Database the transaction was begun against.
            timeout: Timeout the transaction was begun with.
            read_only: Enforce the client-side read-only mutation check because
                this directly constructed wrapper receives a caller-supplied session
                and transaction that Voyager did not open in read mode. Applies
                whatever the server product is; ``driver`` is only used to detect
                Memgraph for the engine label and to report the product label.
            falkordb_read_only: Reject recognized mutations client-side because
                the transaction is read-only on FalkorDB over Bolt or the server
                product is not positively recognised as Neo4j or Memgraph.
            driver: Optional async Bolt driver used to detect the server product.
            server_product: Optional already-detected server product label; kept
                when ``driver`` is omitted or reports no product.
        """
        explicit_product = (
            server_product.strip()
            if isinstance(server_product, str) and server_product.strip()
            else None
        )
        if explicit_product is not None and explicit_product.lower() == "falkordb":
            raise _falkordb_bolt_transaction_error()
        info = ServerInfo()
        checked = explicit_product is not None
        if driver is not None:
            get_info = getattr(driver, "get_server_info", None)
            if callable(get_info) and not inspect.iscoroutinefunction(get_info):
                info = _server_info_from_neo4j(get_info())
                if _is_falkordb_server_info(info):
                    raise _falkordb_bolt_transaction_error()
                if explicit_product is None and info.product is not None:
                    explicit_product = info.product
                checked = True
        raw_info = _raw_async_bolt_server_info(session, tx)
        if _is_falkordb_server_info(raw_info):
            raise _falkordb_bolt_transaction_error()
        if not checked and (raw_info.product is not None or raw_info.agent is not None):
            info = raw_info
            if explicit_product is None and info.product is not None:
                explicit_product = info.product
            checked = True
        self._engine = _resolve_bolt_engine(engine)
        if (
            (read_only or falkordb_read_only)
            and self._engine != "memgraph"
            and _is_memgraph_server_info(info)
        ):
            self._engine = "memgraph"
        self._database = database
        self._timeout = timeout
        self._read_only = bool(read_only)
        self._driver = driver
        self._bolt_read_only = bool(falkordb_read_only or read_only)
        self._read_only_product = explicit_product
        self._read_only_resolved = not self._read_only
        self._falkordb_checked = checked
        self._session = session
        self._tx = tx
        self._state = "ACTIVE"
        self._open_stream = False
        self._active_stream: Any = None

    async def _ensure_not_falkordb_bolt(self) -> None:
        """Refuses FalkorDB over Bolt, whose Bolt listener ignores ``ROLLBACK``."""
        if self._falkordb_checked:
            if (
                isinstance(self._read_only_product, str)
                and self._read_only_product.lower() == "falkordb"
            ):
                raise _falkordb_bolt_transaction_error()
            return
        info = ServerInfo()
        if self._driver is not None:
            get_info = getattr(self._driver, "get_server_info", None)
            if callable(get_info):
                info = _server_info_from_neo4j(await _await_if_needed(get_info()))
        if self._engine != "memgraph" and _is_memgraph_server_info(info):
            self._engine = "memgraph"
        if info.product is not None:
            self._read_only_product = info.product
        self._falkordb_checked = True
        if _is_falkordb_server_info(info):
            raise _falkordb_bolt_transaction_error()

    async def _resolve_read_only(self) -> None:
        """Detects the server product before the first read-only statement."""
        if self._read_only_resolved or not self._read_only:
            return
        await self._ensure_not_falkordb_bolt()
        self._bolt_read_only = True
        self._read_only_resolved = True

    def _engine_name(self) -> str:
        """Returns `'memgraph'` for Memgraph transactions and `'neo4j'` otherwise."""
        return _resolve_bolt_engine(getattr(self, "_engine", None), getattr(self, "_dialect", None))

    @property
    def state(self) -> str:
        """Returns the lifecycle state."""
        return self._state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction accepts statements."""
        if self._state != "ACTIVE":
            return False
        closed = getattr(self._tx, "closed", None)
        if callable(closed):
            try:
                return not bool(closed())
            except Exception:
                return True
        return True

    @property
    def supports_savepoints(self) -> bool:
        """Bolt transactions have no savepoints."""
        return False

    def cancel(self) -> bool:
        """Cancels the async driver transaction via ``AsyncTransaction.cancel()`` if active."""
        if self._state != "ACTIVE":
            return False
        cancel_fn = getattr(self._tx, "cancel", None)
        if not callable(cancel_fn):
            return False
        try:
            cancel_fn()
            self._state = "FAILED"
            return True
        except Exception:
            return False

    def _mark_failed(self) -> None:
        """Marks the transaction aborted after a statement/driver error."""
        self._state = "FAILED"

    async def _close_session(self) -> None:
        """Closes the leased driver session without masking the active error."""
        try:
            await self._session.close()
        except Exception:
            pass

    def _ensure_no_open_stream(self) -> None:
        """Fails fast when a stream is open on this transaction."""
        if self._open_stream:
            raise _transaction_error(
                "an active stream is open on this transaction; close or exhaust it first",
                engine=self._engine_name(),
            )

    def _clear_open_stream(self) -> None:
        """Clears the open-stream fail-fast flag."""
        self._open_stream = False
        self._active_stream = None

    def _reject_statement_options(
        self,
        *,
        database: str | None,
        timeout: float | None,
        tx_metadata: Mapping[str, Any] | None,
        bookmarks: Sequence[str] | None,
    ) -> None:
        """Warns or errors for options a Bolt transaction cannot apply per statement."""
        if database is not None and database == self._database:
            database = None
        if timeout is not None and timeout == self._timeout:
            timeout = None
        apply_bridge_options(
            self._engine_name(),
            supported=frozenset(),
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            in_transaction=True,
            fixed_database=self._database,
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
    ) -> AsyncBridgeStream:
        """Opens a pull-based stream on the async driver transaction.

        Args:
            statement: Cypher statement.
            parameters: Query parameters.
            fetch_size: Maximum records pulled per batch.
            database: Optional target database override for the stream.
            timeout: Optional timeout in seconds for opening and pulling chunks.
            tx_metadata: Optional metadata dictionary for the stream.
            bookmarks: Optional causal bookmarks waited upon before streaming.

        Returns:
            An async server-streaming bridge stream yielding record dictionaries.
        """
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute query on inactive transaction", engine=self._engine_name()
            )
        self._ensure_no_open_stream()
        await self._resolve_read_only()
        await self._ensure_not_falkordb_bolt()
        _reject_bolt_read_only_mutation(
            statement,
            client_side_check=self._bolt_read_only,
            product=self._read_only_product,
        )
        validate_pagination_parameters(statement, parameters, dialect=self._engine_name())
        self._reject_statement_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        fetch_size = max(1, int(fetch_size))
        try:
            result = await _await_if_needed(
                self._tx.run(statement, _adapt_bolt_parameters(parameters or {}))
            )
            keys = await _await_if_needed(result.keys()) if hasattr(result, "keys") else ()
        except BaseException:
            self._mark_failed()
            raise
        columns = tuple(str(key) for key in keys)
        consumed_summary = [False]

        async def _capture_summary() -> None:
            if consumed_summary[0]:
                return
            consumed_summary[0] = True
            consume_fn = getattr(result, "consume", None)
            if callable(consume_fn):
                summary_raw = await _await_if_needed(consume_fn())
                stream._set_summary(_neo4j_summary_to_voyager(summary_raw))

        async def _chunks() -> Any:
            buffer: list[dict[str, Any]] = []
            if hasattr(result, "__aiter__"):
                async for record in result:
                    buffer.append(_normalize_bolt_record(record))
                    if len(buffer) >= fetch_size:
                        yield BridgeStreamChunk(buffer, columns=columns)
                        buffer = []
            else:
                records = await _await_if_needed(result.data())
                for record in records:
                    buffer.append(_normalize_bolt_record(record))
                    if len(buffer) >= fetch_size:
                        yield BridgeStreamChunk(buffer, columns=columns)
                        buffer = []
            if buffer:
                yield BridgeStreamChunk(buffer, columns=columns)
            await _capture_summary()

        async def _close() -> None:
            try:
                await _capture_summary()
            finally:
                self._clear_open_stream()

        self._open_stream = True
        stream = AsyncBridgeStream(
            _chunks(),
            columns=columns,
            is_server_streaming=True,
            close_callback=_close,
            gc_callback=self._clear_open_stream,
        )
        self._active_stream = stream
        return stream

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
        """Runs a Cypher statement inside the transaction."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute query on inactive transaction", engine=self._engine_name()
            )
        self._ensure_no_open_stream()
        await self._resolve_read_only()
        await self._ensure_not_falkordb_bolt()
        validate_pagination_parameters(statement, parameters, dialect=self._engine_name())
        self._reject_statement_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        engine = self._engine_name()
        _reject_bolt_read_only_mutation(
            statement,
            client_side_check=self._bolt_read_only,
            product=self._read_only_product,
        )
        try:
            return await _bolt_execute_async(self._tx.run, statement, parameters, engine=engine)
        except BaseException:
            self._mark_failed()
            raise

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
        """Runs a Cypher statement and returns a canonical Apache Arrow Table."""
        return records_to_arrow(
            await self.execute(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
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
        """Runs a Cypher statement and returns a Polars DataFrame."""
        return arrow_table_to_polars(
            await self.execute_to_arrow(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
        )

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Runs a bulk plan on the transaction's driver transaction."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute bulk plan on inactive transaction", engine=self._engine_name()
            )
        self._ensure_no_open_stream()
        await self._resolve_read_only()
        await self._ensure_not_falkordb_bolt()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0

        try:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    _reject_bolt_read_only_mutation(
                        statement,
                        client_side_check=self._bolt_read_only,
                        product=self._read_only_product,
                    )
                    total_records += len(b.get("batch", []))
                    await _consume_bolt_result_async(
                        await self._tx.run(statement, _adapt_bolt_parameters(b))
                    )
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    _reject_bolt_read_only_mutation(
                        batch_item.statement,
                        client_side_check=self._bolt_read_only,
                        product=self._read_only_product,
                    )
                    total_batches += 1
                    total_records += len(batch_item.parameters.get("batch", []))
                    await _consume_bolt_result_async(
                        await self._tx.run(
                            batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
                        )
                    )
        except ReadOnlyViolation:
            raise
        except BaseException:
            self._mark_failed()
            raise

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    async def commit(self) -> None:
        """Commits the transaction and closes the driver session.

        Raises ``UNSUPPORTED_FEATURE`` if the server product is FalkorDB over Bolt.
        """
        await self._ensure_not_falkordb_bolt()
        self._ensure_no_open_stream()
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot commit inactive transaction", engine=self._engine_name()
            )
        try:
            await self._tx.commit()
            self._state = "COMMITTED"
        except BaseException:
            self._mark_failed()
            raise
        finally:
            await self._close_session()

    async def rollback(self) -> None:
        """Rolls the transaction back and closes the driver session.

        Raises ``UNSUPPORTED_FEATURE`` if the server product is FalkorDB over Bolt.
        """
        await self._ensure_not_falkordb_bolt()
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error(
                "Cannot rollback inactive transaction", engine=self._engine_name()
            )
        stream = self._active_stream
        self._active_stream = None
        if stream is not None:
            try:
                await stream.close()
            except Exception:
                pass
        self._open_stream = False
        try:
            await self._tx.rollback()
            self._state = "ROLLED_BACK"
        except BaseException:
            self._mark_failed()
            raise
        finally:
            await self._close_session()

    async def savepoint(self, name: str) -> None:
        """Raises because Bolt engines do not support savepoints."""
        raise _transaction_error(
            "Neo4j/Memgraph Bolt transactions do not support savepoints; "
            "use Apache AGE/PostgreSQL for real savepoints",
            engine=self._engine_name(),
        )

    async def rollback_to_savepoint(self, name: str) -> None:
        """Raises because Bolt engines do not support savepoints."""
        raise _transaction_error(
            "Neo4j/Memgraph Bolt transactions do not support savepoints; "
            "use Apache AGE/PostgreSQL for real savepoints",
            engine=self._engine_name(),
        )

    async def release_savepoint(self, name: str) -> None:
        """Raises because Bolt engines do not support savepoints."""
        raise _transaction_error(
            "Neo4j/Memgraph Bolt transactions do not support savepoints; "
            "use Apache AGE/PostgreSQL for real savepoints",
            engine=self._engine_name(),
        )
