"""PostgreSQL and Apache AGE bridge implementations."""

from __future__ import annotations

import asyncio
import datetime
import importlib
import itertools
import re
import threading
import time
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from typing import Any

import polars as pl

from voyager_ogm._voyager_rs import pgq_unavailable_guidance
from voyager_ogm.agtype import decode_agtype
from voyager_ogm.bridges.base import (
    BridgeResult,
    BridgeStreamChunk,
    BufferedBridgeStream,
    BulkExecutionResult,
    GeneratorBridgeStream,
    NotificationPosition,
    QueryNotification,
    QuerySummary,
    ServerInfo,
    SyncBridgeStreamAsAsync,
    _validate_savepoint_name,
    apply_bridge_options,
    validate_graph_name,
    validate_pagination_parameters,
)
from voyager_ogm.codecs import (
    arrow_table_to_polars,
    pg_column_hints_from_description,
    records_to_arrow,
    records_to_polars,
    strip_json_markers,
    unwrap_json_marker,
)
from voyager_ogm.errors import (
    ReadOnlyViolation,
    VoyagerInputValueError,
    VoyagerRuntimeError,
    _transaction_error,
    wrap_driver_error,
)
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.types import Duration, Json, parse_pg_interval_text


def _bulk_read_only_error() -> ReadOnlyViolation:
    """Builds the coded error for bulk writes on a read-only bridge."""
    return ReadOnlyViolation(
        "bulk execution is not allowed in read-only mode",
        code="READ_ONLY_VIOLATION",
        context={"engine": "postgres", "layer": "bridge"},
    )


@contextmanager
def _pg_cancel_timer(
    conn: Any, timeout: float | None, engine: str
) -> Generator[threading.Event | None]:
    """Schedules `conn.cancel()` after `timeout` seconds and remaps cancellation to `TIMEOUT`."""
    if timeout is None:
        yield None
        return
    fired = threading.Event()
    cancel_fn = getattr(conn, "cancel", None)

    def _trigger() -> None:
        fired.set()
        if callable(cancel_fn):
            try:
                cancel_fn()
            except Exception:
                pass

    timer = threading.Timer(float(timeout), _trigger)
    timer.daemon = True
    timer.start()
    try:
        yield fired
    except Exception as exc:
        if fired.is_set():
            raise wrap_driver_error(exc, code="TIMEOUT", engine=engine, backend="bridge") from exc
        raise
    finally:
        timer.cancel()


_PSYCOPG2_TRANSACTION_STATUS = {
    0: "IDLE",
    1: "ACTIVE",
    2: "INTRANS",
    3: "INERROR",
    4: "UNKNOWN",
}


def _pg_transaction_status(conn: Any) -> str | None:
    """Returns the normalised transaction status name for psycopg 3 or psycopg2."""
    info = getattr(conn, "info", None)
    if info is not None and hasattr(info, "transaction_status"):
        return _pg_normalise_transaction_status(info.transaction_status)
    getter = getattr(conn, "get_transaction_status", None)
    if callable(getter):
        try:
            status = getter()
        except Exception:
            return None
        return _pg_normalise_transaction_status(status)
    return None


def _pg_normalise_transaction_status(status: Any) -> str | None:
    """Normalises psycopg 3 status enums and psycopg2 integer constants to one name."""
    if status is None:
        return None
    name = getattr(status, "name", None)
    if isinstance(name, str):
        return name.upper()
    if isinstance(status, int):
        return _PSYCOPG2_TRANSACTION_STATUS.get(status, "UNKNOWN")
    return str(status).upper()


def _pg_connection_closed(conn: Any) -> bool:
    """Returns whether a psycopg connection reports itself closed."""
    value = getattr(conn, "closed", 0)
    try:
        return bool(value)
    except Exception:
        return False


def _pg_require_read_only_caller_connection(conn: Any) -> None:
    """Rejects a caller connection that cannot be trusted to start read-only work.

    A connection in psycopg's implicit transaction (``autocommit=False``) or one
    that another caller already opened work on would make the read-only wrapper
    skip its ``BEGIN``. Read-only mode never toggles the caller's autocommit flag,
    so those handles are rejected instead.
    """
    autocommit = getattr(conn, "autocommit", None)
    status = _pg_transaction_status(conn)
    if autocommit is True and status in (None, "IDLE"):
        return
    raise VoyagerInputValueError(
        "read_only=True requires a caller-supplied PostgreSQL connection with "
        "autocommit=True that is idle (no open transaction); pass a URI, or a "
        "connection created with autocommit=True",
        code="READ_ONLY_UNSUPPORTED",
        context={"engine": "postgres", "layer": "bridge"},
    )


@contextmanager
def _pg_read_only_setup_scope(conn: Any) -> Generator[None, None, None]:
    """Runs bridge setup under ``BEGIN TRANSACTION READ ONLY`` when possible.

    Setup reads (the AGE extension probe and the agtype OID lookup) must not leave
    an implicit write-capable transaction behind. On an autocommit, idle
    connection they run inside an explicit read-only transaction. A connection
    already in a transaction is left alone; the read-only scope reuses it.
    """
    if getattr(conn, "autocommit", None) is not True or _pg_transaction_status(conn) not in (
        None,
        "IDLE",
    ):
        yield
        return
    with conn.cursor() as cur:
        cur.execute("BEGIN TRANSACTION READ ONLY")
    try:
        yield
    except BaseException:
        try:
            with conn.cursor() as cur:
                cur.execute("ROLLBACK")
        except Exception:
            pass
        raise
    else:
        with conn.cursor() as cur:
            cur.execute("COMMIT")


_STREAM_CURSOR_IDS = itertools.count(1)


def _pg_uses_server_cursor(conn: Any) -> bool:
    """Returns whether a named psycopg cursor can be used on this connection.

    A named (server-side) cursor requires a transaction. psycopg on an
    autocommit connection outside an explicit transaction has none, so those
    streams fall back to client-side chunking.
    """
    if getattr(conn, "autocommit", True) is False:
        return True
    return _pg_transaction_status(conn) in ("INTRANS", "ACTIVE")


def _pg_standard_conforming_strings(conn: Any) -> bool:
    """Returns the connection's ``standard_conforming_strings`` setting.

    PostgreSQL reports the GUC in its parameter status, so this needs no query.
    Drivers without the accessor default to the modern ``on`` setting.
    """
    getters: list[Any] = []
    legacy_getter = getattr(conn, "get_parameter_status", None)
    if callable(legacy_getter):
        getters.append(legacy_getter)
    info = getattr(conn, "info", None)
    info_getter = getattr(info, "parameter_status", None)
    if callable(info_getter):
        getters.append(info_getter)
    for getter in getters:
        try:
            value = getter("standard_conforming_strings")
        except Exception:
            continue
        if value is not None:
            return str(value).strip().lower() != "off"
    return True


def _pg_is_escape_string_prefix(statement: str, quote_index: int) -> bool:
    """Returns whether the quote at ``quote_index`` opens an ``E'...'`` literal.

    The ``E``/``e`` prefix only counts when it is adjacent to the quote and is not
    the tail of a longer identifier, so ``somee'...'`` stays an ordinary string.
    """
    if quote_index == 0 or statement[quote_index - 1] not in "Ee":
        return False
    if quote_index >= 2:
        before_prefix = statement[quote_index - 2]
        if before_prefix.isalnum() or before_prefix in "_$":
            return False
    return True


def _pg_has_multiple_statements(statement: str, standard_conforming_strings: bool = True) -> bool:
    """Returns whether ``statement`` holds more than one top-level SQL command.

    Quotes, dollar-quoted bodies and comments are skipped, so a semicolon
    inside them does not count as a statement separator. Backslash escapes a
    quote only inside ``E'...'`` literals, or in every single-quoted literal when
    the connection runs with ``standard_conforming_strings`` disabled.
    """
    i = 0
    n = len(statement)
    seen_terminator = False
    while i < n:
        ch = statement[i]
        if ch in ("'", '"'):
            quote = ch
            escapes = quote == "'" and (
                not standard_conforming_strings or _pg_is_escape_string_prefix(statement, i)
            )
            i += 1
            while i < n:
                if escapes and statement[i] == "\\":
                    i += 2
                    continue
                if statement[i] == quote:
                    if i + 1 < n and statement[i + 1] == quote:
                        i += 2
                        continue
                    i += 1
                    break
                i += 1
            continue
        if ch == "-" and statement.startswith("--", i):
            end = re.search(r"[\r\n]", statement[i + 2 :])
            if end is None:
                return False
            i = i + 2 + end.start() + 1
            continue
        if ch == "/" and statement.startswith("/*", i):
            depth = 1
            i += 2
            while i < n and depth:
                if statement.startswith("/*", i):
                    depth += 1
                    i += 2
                elif statement.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if ch == "$":
            match = _DOLLAR_QUOTE_RE.match(statement, i)
            if match is not None:
                tag = match.group(0)
                body_end = statement.find(tag, match.end())
                if body_end == -1:
                    return False
                i = body_end + len(tag)
                continue
        if ch == ";":
            seen_terminator = True
            i += 1
            continue
        if seen_terminator and not ch.isspace():
            return True
        i += 1
    return False


def _execute_read_only_statement(conn: Any, cursor: Any, stmt: str, params: Any) -> None:
    """Executes one read-only statement without allowing a multi-statement escape.

    psycopg 3 uses the simple query protocol for ``execute(query)`` without
    parameters, and that protocol runs every ``;``-separated statement (see
    ``BaseCursor._execute_send`` in psycopg). A statement such as
    ``COMMIT; INSERT ...`` would therefore end the read-only transaction first.
    ``prepare=True`` sends the statement as Parse/Bind/Execute instead, where
    PostgreSQL rejects multiple commands in a prepared statement. Connections
    that disabled statement preparation use a one-command pipeline, whose
    commands always go through ``PQsendQueryParams``.
    """
    if hasattr(conn, "pgconn"):
        if getattr(conn, "prepare_threshold", 0) is None:
            with conn.pipeline():
                cursor.execute(stmt, params or None)
        else:
            cursor.execute(stmt, params or None, prepare=True)
        return
    # psycopg2 only speaks the simple protocol, so a top-level semicolon is the
    # only way to run several statements in one call.
    if _pg_has_multiple_statements(stmt, _pg_standard_conforming_strings(conn)):
        raise ReadOnlyViolation(
            "multiple statements are not allowed in read-only mode",
            code="READ_ONLY_VIOLATION",
            context={"engine": "postgres", "layer": "bridge"},
        )
    cursor.execute(stmt, params or None)


def _description_type_oid(description: Any) -> int | None:
    """Returns the PostgreSQL type OID from a cursor description entry."""
    type_code = getattr(description, "type_code", None)
    if isinstance(type_code, int):
        return type_code
    oid = getattr(type_code, "oid", None)
    if isinstance(oid, int):
        return oid
    if isinstance(description, (list, tuple)) and len(description) > 1:
        value = description[1]
        if isinstance(value, int):
            return value
        oid = getattr(value, "oid", None)
        if isinstance(oid, int):
            return oid
    return None


def _postgres_agtype_oid(conn: Any) -> int | None:
    """Returns the server's ``agtype`` type OID, or None when AGE is not installed."""
    try:
        with conn.cursor() as cur:
            cur.execute(
                "SELECT oid FROM pg_catalog.pg_type "
                "WHERE typname = 'agtype' AND typnamespace = 'ag_catalog'::regnamespace"
            )
            row = cur.fetchone()
    except Exception:
        return None
    if not row:
        return None
    oid = row[0]
    return oid if isinstance(oid, int) else None


def setup_postgres_age(conn: Any, force: bool = False, *, read_only: bool = False) -> None:
    """Configures a PostgreSQL connection for Apache AGE if required or installed.

    Executes `LOAD 'age'; SET search_path = ag_catalog, "$user", public;`.
    If `force` is True (e.g. for `age://` schemes), the setup runs unconditionally and raises on failure.
    If `force` is False (e.g. for `postgresql://` schemes or user-supplied connections), it first verifies
    whether the 'age' extension is installed via `SELECT 1 FROM pg_extension WHERE extname = 'age'`;
    if the extension is absent, plain PostgreSQL remains untouched. When `read_only`
    is true the setup runs inside an explicit read-only transaction and leaves no
    open transaction behind.
    """
    if conn is None or not hasattr(conn, "cursor"):
        return
    if getattr(conn, "_voyager_age_initialized", False):
        return

    def _setup() -> None:
        should_setup = force
        if not should_setup:
            try:
                with conn.cursor() as cur:
                    if not hasattr(cur, "fetchone"):
                        return
                    cur.execute("SELECT 1 FROM pg_extension WHERE extname = 'age'")
                    row = cur.fetchone()
                    if row:
                        should_setup = True
            except Exception:
                return

        if should_setup:
            with conn.cursor() as cur:
                cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
            try:
                conn._voyager_age_initialized = True
            except Exception:
                pass

    if read_only:
        with _pg_read_only_setup_scope(conn):
            _setup()
    else:
        _setup()


def _format_pg_duration_text(dur: Duration) -> str:
    """Formats a :class:`Duration` into PostgreSQL ``interval`` text syntax."""
    total_us = dur.seconds * 1_000_000 + dur.nanoseconds // 1_000
    if dur.months == 0 and dur.days == 0 and total_us == 0:
        return "0 seconds"
    sign = "-" if total_us < 0 else ""
    abs_us = abs(total_us)
    secs, us = divmod(abs_us, 1_000_000)
    return f"{dur.months} mons {dur.days} days {sign}{secs}.{us:06d} seconds"


_JSON_CAST_RE = re.compile(
    r"\s*::\s*(?:[A-Za-z_][A-Za-z0-9_$]*\s*\.\s*)?(?:jsonb|json)\b", re.IGNORECASE
)


def _placeholder_forces_json(statement: str, position: int) -> bool:
    """Returns whether the placeholder ending at ``position`` is cast to json/jsonb."""
    return _JSON_CAST_RE.match(statement, position) is not None


def _pg_json_adapter(value: Any) -> Any:
    """Wraps a value for psycopg so PostgreSQL binds it as ``jsonb``."""
    try:
        from psycopg.types.json import Jsonb

        return Jsonb(value)
    except ImportError:
        try:
            extras = importlib.import_module("psycopg2.extras")
            return extras.Json(value)
        except ImportError:
            return value


def _encode_pg_array_element(value: Any) -> Any:
    """Adapts one element of a PostgreSQL array parameter.

    psycopg cannot adapt a raw ``dict``; inside an array each mapping becomes a
    ``jsonb`` element (giving ``jsonb[]``), and nested lists recurse so they
    become multidimensional arrays. Explicit ``Json(...)`` elements keep their
    JSON element type.
    """
    if isinstance(value, Json):
        return _pg_json_adapter(unwrap_json_marker(value)[1])
    if isinstance(value, Mapping):
        return _pg_json_adapter(value)
    if isinstance(value, tuple):
        return tuple(_encode_pg_array_element(item) for item in value)
    if isinstance(value, list):
        return [_encode_pg_array_element(item) for item in value]
    return value


def _encode_pg_parameter(value: Any, *, force_json: bool) -> Any:
    """Chooses the PostgreSQL parameter encoding for one value.

    The rule matches the native driver and psycopg: ``Json(...)`` wrappers and
    maps bind as ``jsonb``; an explicit ``::json``/``::jsonb`` cast forces the
    whole value into one JSON document (including empty and nested lists, so
    ``[]`` becomes ``[]``, never ``{}``). Without a cast a list stays a SQL
    array: a list of dicts becomes ``jsonb[]``, a list of scalars a typed array,
    and nested lists a multidimensional array. An empty list therefore remains
    an empty array literal for array-typed slots.
    """
    explicit, unwrapped = unwrap_json_marker(value)
    if explicit or force_json or isinstance(unwrapped, Mapping):
        return _pg_json_adapter(unwrapped)
    if isinstance(value, (list, tuple)):
        # Use the original list so nested ``Json(...)`` markers keep their JSON
        # element type instead of being flattened by ``unwrap_json_marker``.
        return _encode_pg_array_element(value)
    return unwrapped


def _configure_pg_adapters(cursor: Any) -> bool:
    """Registers per-cursor ``interval`` loader and ``Duration`` dumper on psycopg 3 cursors."""
    adapters = getattr(cursor, "adapters", None)
    if adapters is None:
        return False
    try:
        from psycopg.adapt import Dumper, Loader
    except ImportError:
        return False

    class _VoyagerIntervalLoader(Loader):
        def load(self, data: Any) -> Any:
            text = bytes(data).decode("utf-8")
            try:
                return parse_pg_interval_text(text)
            except ValueError:
                try:
                    from psycopg.types.datetime import IntervalLoader

                    return Duration.from_timedelta(
                        IntervalLoader(self.oid, self.connection).load(data)
                    )
                except Exception:
                    return text

    class _VoyagerDurationDumper(Dumper):
        oid = 1186  # PostgreSQL INTERVAL OID

        def dump(self, obj: Duration) -> bytes:
            return _format_pg_duration_text(obj).encode("utf-8")

    adapters.register_loader("interval", _VoyagerIntervalLoader)
    adapters.register_dumper(Duration, _VoyagerDurationDumper)
    return True


def _normalize_pg_fallback_value(val: Any) -> Any:
    """Converts ``datetime.timedelta`` values to :class:`Duration` when cursor adapters are absent."""
    if isinstance(val, datetime.timedelta):
        return Duration.from_timedelta(val)
    if isinstance(val, list):
        return [_normalize_pg_fallback_value(item) for item in val]
    if isinstance(val, dict):
        return {k: _normalize_pg_fallback_value(v) for k, v in val.items()}
    return val


_DOLLAR_QUOTE_RE = re.compile(r"\$([A-Za-z_][A-Za-z0-9_]*)?\$")


def _escape_age_cypher_percent(statement: str) -> str:
    """Escapes ``%`` inside AGE Cypher dollar-quoted bodies and literals for psycopg.

    psycopg treats any unescaped ``%`` in a parameterized statement as a format
    placeholder, so a Cypher modulo operator (``p.age % $__v0``) or ``%`` inside a
    Cypher string literal would crash unless doubled to ``%%``, while the outer
    ``cypher(..., %s)`` parameter placeholder outside ``$$ ... $$`` must stay
    ``%s``.
    """
    out: list[str] = []
    i = 0
    n = len(statement)
    while i < n:
        ch = statement[i]
        if ch in ("'", '"'):
            quote = ch
            start = i
            i += 1
            while i < n:
                if statement[i] == quote:
                    if i + 1 < n and statement[i + 1] == quote:
                        i += 2
                        continue
                    i += 1
                    break
                i += 1
            out.append(statement[start:i].replace("%", "%%"))
        elif ch == "-" and statement.startswith("--", i):
            comment_end = re.search(r"[\r\n]", statement[i + 2 :])
            if comment_end is None:
                out.append(statement[i:].replace("%", "%%"))
                break
            end_index = i + 2 + comment_end.start()
            out.append(statement[i : end_index + 1].replace("%", "%%"))
            i = end_index + 1
        elif ch == "/" and statement.startswith("/*", i):
            end = statement.find("*/", i + 2)
            if end == -1:
                out.append(statement[i:].replace("%", "%%"))
                break
            out.append(statement[i : end + 2].replace("%", "%%"))
            i = end + 2
        elif ch == "$":
            m = _DOLLAR_QUOTE_RE.match(statement, i)
            if m is not None:
                tag = m.group(0)
                body_start = m.end()
                body_end = statement.find(tag, body_start)
                if body_end == -1:
                    out.append(tag)
                    out.append(statement[body_start:].replace("%", "%%"))
                    break
                out.append(tag)
                out.append(statement[body_start:body_end].replace("%", "%%"))
                out.append(tag)
                i = body_end + len(tag)
            else:
                out.append(ch)
                i += 1
        elif ch == "%":
            if statement.startswith("%s", i):
                out.append("%s")
                i += 2
            else:
                out.append("%%")
                i += 1
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def _pg_server_version_string(conn: Any) -> str | None:
    """Reads PostgreSQL server_version from connection metadata or SHOW server_version."""
    info = getattr(conn, "info", None)
    if info is not None:
        param_status = getattr(info, "parameter_status", None)
        if callable(param_status):
            try:
                raw = param_status("server_version")
                if isinstance(raw, str) and raw.strip():
                    return raw.strip()
            except Exception:
                pass
        numeric = getattr(info, "server_version", None)
        if isinstance(numeric, int) and numeric > 0:
            major = numeric // 10_000
            minor = numeric % 100
            return f"{major}.{minor}"
    try:
        with conn.cursor() as cur:
            cur.execute("SHOW server_version")
            row = cur.fetchone()
        if row and row[0]:
            return str(row[0]).strip()
    except Exception:
        pass
    return None


def _pgq_unavailable_guidance(server_version: str | None) -> str:
    """Returns the shared Rust guidance string for a server without SQL/PGQ."""
    return pgq_unavailable_guidance(server_version)


def _pg_probe_pgq_catalog(conn: Any) -> bool:
    """Runs the SQL/PGQ catalog probe, letting any error propagate."""
    with conn.cursor() as cur:
        cur.execute("SELECT to_regclass('pg_catalog.pg_propgraph_element') IS NOT NULL")
        row = cur.fetchone()
    return bool(row and row[0])


def _pg_release_pgq_savepoint(conn: Any, rollback: bool) -> None:
    """Releases (or rolls back to) the probe savepoint, ignoring cleanup failures."""
    statement = (
        "ROLLBACK TO SAVEPOINT voyager_pgq_probe"
        if rollback
        else "RELEASE SAVEPOINT voyager_pgq_probe"
    )
    try:
        with conn.cursor() as cur:
            cur.execute(statement)
    except Exception:
        pass


def _probe_pgq_support_sync(conn: Any) -> tuple[bool, str | None]:
    """Probes and caches SQL/PGQ catalog capability on one physical PostgreSQL connection.

    Errors are never cached as "unsupported": the probe is retried once, then
    propagates. Inside a transaction it runs under a savepoint so a failed probe
    cannot abort the caller's transaction.
    """
    cached = getattr(conn, "_voyager_pgq_support", None)
    if isinstance(cached, tuple) and len(cached) == 2:
        return bool(cached[0]), cached[1]

    status = _pg_transaction_status(conn)
    if status not in (None, "IDLE", "INTRANS", "ACTIVE"):
        raise _transaction_error(
            "cannot check SQL/PGQ support while the transaction is aborted; roll back first",
            engine="postgres",
        )

    savepoint = False
    autocommit = getattr(conn, "autocommit", True)
    if status in ("INTRANS", "ACTIVE") or autocommit is False:
        try:
            with conn.cursor() as cur:
                cur.execute("SAVEPOINT voyager_pgq_probe")
            savepoint = True
        except Exception:
            savepoint = False

    try:
        try:
            supported = _pg_probe_pgq_catalog(conn)
        except Exception:
            if savepoint:
                _pg_release_pgq_savepoint(conn, rollback=True)
            supported = _pg_probe_pgq_catalog(conn)
    except Exception:
        if savepoint:
            _pg_release_pgq_savepoint(conn, rollback=True)
        raise
    if savepoint:
        _pg_release_pgq_savepoint(conn, rollback=False)

    server_version = _pg_server_version_string(conn)
    result = (supported, server_version)
    try:
        conn._voyager_pgq_support = result
    except Exception:
        pass
    return result


class PostgresBridge:
    """Synchronous PostgreSQL driver bridge (psycopg 3 / psycopg2) with zero-copy Polars output."""

    def __init__(
        self,
        connection: Any,
        graph_name: str | None = None,
        *,
        dialect: str | None = None,
        read_only: bool = False,
    ) -> None:
        """Initializes PostgresBridge.

        Args:
            connection: PostgreSQL connection instance (e.g. psycopg.Connection).
            graph_name: Optional Apache AGE graph name to target.
            dialect: Optional default query dialect (e.g. ``"age"`` or ``"sql_pgq"``).
                When omitted, defaults to ``"age"`` if AGE initialization succeeded on
                ``connection`` and ``"sql_pgq"`` otherwise.
            read_only: Begin read-only transactions and reject writes on every statement.
        """
        if graph_name is not None:
            validate_graph_name(graph_name)
        self.conn = connection
        self._conn = connection
        self.graph_name = graph_name
        self.read_only = bool(read_only)
        if self.read_only:
            _pg_require_read_only_caller_connection(self.conn)
        setup_postgres_age(self.conn, force=False, read_only=self.read_only)
        is_age_initialized = getattr(self.conn, "_voyager_age_initialized", False) is True
        self.dialect: str = (
            dialect if dialect is not None else ("age" if is_age_initialized else "sql_pgq")
        )
        if is_age_initialized and self.read_only:
            with _pg_read_only_setup_scope(self.conn):
                self._agtype_oid = _postgres_agtype_oid(self.conn)
        else:
            self._agtype_oid = _postgres_agtype_oid(self.conn) if is_age_initialized else None
        self._cancel_lock = threading.Lock()
        self._active_cancel_events: list[threading.Event] = []

    def ensure_pgq_support(self) -> None:
        """Ensures the PostgreSQL server supports SQL/PGQ, probing the physical connection."""
        if self.read_only:
            with _pg_read_only_setup_scope(self.conn):
                supported, server_version = _probe_pgq_support_sync(self.conn)
        else:
            supported, server_version = _probe_pgq_support_sync(self.conn)
        if not supported:
            ctx: dict[str, Any] = {"engine": "postgres", "backend": "bridge"}
            if server_version:
                ctx["server_version"] = server_version
            raise VoyagerRuntimeError(
                _pgq_unavailable_guidance(server_version),
                code="POSTGRES_PGQ_UNAVAILABLE",
                context=ctx,
            )

    @contextmanager
    def _read_only_scope(self) -> Generator[None, None, None]:
        """Runs one statement inside ``BEGIN TRANSACTION READ ONLY`` when needed.

        Explicit transactions already start read-only. A caller-owned connection
        that is already inside a transaction is left alone; the scope never mutates
        the caller's handle or ends their transaction.
        """
        if not self.read_only:
            yield
            return
        status = _pg_transaction_status(self.conn)
        if status in ("INTRANS", "ACTIVE"):
            raise VoyagerInputValueError(
                "read_only=True cannot run inside a transaction opened on the caller's "
                "PostgreSQL connection; commit or roll back that transaction first",
                code="READ_ONLY_UNSUPPORTED",
                context={"engine": "postgres", "layer": "bridge"},
            )
        with self.conn.cursor() as cur:
            cur.execute("BEGIN TRANSACTION READ ONLY")
        try:
            yield
        except BaseException:
            try:
                with self.conn.cursor() as cur:
                    cur.execute("ROLLBACK")
            except Exception:
                pass
            raise
        else:
            with self.conn.cursor() as cur:
                cur.execute("COMMIT")

    @contextmanager
    def _track_cancel(self, timeout: float | None) -> Generator[threading.Event, None, None]:
        """Tracks an in-flight psycopg operation so `cancel()` can abort it cleanly."""
        cancel_ev = threading.Event()
        with self._cancel_lock:
            self._active_cancel_events.append(cancel_ev)
        engine = self._pg_engine_name()
        try:
            with _pg_cancel_timer(self.conn, timeout, engine):
                yield cancel_ev
        except Exception as exc:
            if cancel_ev.is_set() and getattr(exc, "code", None) not in ("TIMEOUT", "CANCELLED"):
                raise wrap_driver_error(
                    exc, code="CANCELLED", engine=engine, backend="bridge"
                ) from exc
            raise
        finally:
            with self._cancel_lock:
                try:
                    self._active_cancel_events.remove(cancel_ev)
                except ValueError:
                    pass

    def cancel(self) -> bool:
        """Signals cancellation to active psycopg operations on this bridge's connection."""
        with self._cancel_lock:
            events = list(self._active_cancel_events)
        if not events:
            return False
        for ev in events:
            ev.set()
        cancel_fn = getattr(self.conn, "cancel", None)
        if not callable(cancel_fn):
            return False
        cancel_fn()
        return True

    @contextmanager
    def _collect_notices(
        self, connection: Any, notices: list[QueryNotification]
    ) -> Generator[None, None, None]:
        """Captures PostgreSQL NOTICE diagnostics emitted during cursor execution."""
        add_handler = getattr(connection, "add_notice_handler", None)
        remove_handler = getattr(connection, "remove_notice_handler", None)
        notice_handler = (
            (lambda diag: notices.append(self._pg_notice_to_notification(diag)))
            if callable(add_handler) and callable(remove_handler)
            else None
        )
        legacy_notices = getattr(connection, "notices", None)
        legacy_start = len(legacy_notices) if isinstance(legacy_notices, list) else 0
        if notice_handler is not None and callable(add_handler):
            add_handler(notice_handler)
        try:
            yield
            if notice_handler is None and isinstance(legacy_notices, list):
                for raw_notice in legacy_notices[legacy_start:]:
                    notices.append(self._pg_notice_to_notification(raw_notice))
        finally:
            if notice_handler is not None and callable(remove_handler):
                try:
                    remove_handler(notice_handler)
                except Exception:
                    pass

    def _decode_row(
        self, cursor: Any, row: Sequence[Any], *, convert_timedelta: bool = False
    ) -> tuple[Any, ...]:
        """Decodes PostgreSQL ``agtype`` columns and normalizes fallback intervals."""
        agtype_indices: list[int] = []
        if self._agtype_oid is not None and cursor.description:
            agtype_indices = [
                index
                for index, description in enumerate(cursor.description)
                if _description_type_oid(description) == self._agtype_oid
            ]
        if not agtype_indices and not convert_timedelta:
            return tuple(row)
        decoded = list(row)
        for index in agtype_indices:
            if index < len(decoded) and decoded[index] is not None:
                decoded[index] = decode_agtype(decoded[index])
        if convert_timedelta:
            for index, val in enumerate(decoded):
                if index not in agtype_indices:
                    decoded[index] = _normalize_pg_fallback_value(val)
        return tuple(decoded)

    @property
    def connection(self) -> Any:
        """Returns underlying PostgreSQL connection instance."""
        return self.conn

    def _format_pgq_statement(
        self, statement: str, parameters: dict[str, Any]
    ) -> tuple[str, list[Any] | tuple[Any, ...]]:
        """Formats statement and parameters for PostgreSQL execution."""
        validate_pagination_parameters(statement, parameters)
        if not parameters:
            return statement, ()

        if "cypher(" in statement:
            if not getattr(self.conn, "_voyager_age_initialized", False):
                setup_postgres_age(self.conn, force=True, read_only=self.read_only)
            import json

            escaped_stmt = _escape_age_cypher_percent(statement)
            return escaped_stmt, (json.dumps(strip_json_markers(parameters)),)

        ordered_params: list[Any] = []
        regex = re.compile(r"\$([a-zA-Z0-9_]+)\b")

        def repl(m: re.Match[str]) -> str:
            key = m.group(1)
            if key in parameters:
                ordered_params.append(
                    _encode_pg_parameter(
                        parameters[key],
                        force_json=_placeholder_forces_json(statement, m.end()),
                    )
                )
                return "%s"
            return m.group(0)

        escaped_stmt = statement.replace("%", "%%")
        stmt = regex.sub(repl, escaped_stmt)
        if not ordered_params:
            return statement, ()
        return stmt, ordered_params

    def _pg_notice_to_notification(self, diag: Any) -> QueryNotification:
        """Maps a psycopg Diagnostic (or psycopg2 notice string) to QueryNotification."""
        if isinstance(diag, str):
            text = diag.strip()
            sev = "NOTICE"
            if ":" in text:
                prefix, rest = text.split(":", 1)
                sev = prefix.strip().upper() or "NOTICE"
                desc = rest.strip()
            else:
                desc = text
            return QueryNotification(
                code=sev,
                title=sev,
                description=desc,
                severity=sev,
            )
        sev_raw = getattr(diag, "severity", None) or getattr(diag, "severity_nonlocalized", None)
        severity = str(sev_raw).upper() if isinstance(sev_raw, str) and sev_raw else "NOTICE"
        sqlstate = getattr(diag, "sqlstate", None)
        code = str(sqlstate) if isinstance(sqlstate, str) and sqlstate else severity
        primary = getattr(diag, "message_primary", None)
        desc = str(primary) if isinstance(primary, str) else str(diag)
        detail = getattr(diag, "message_detail", None)
        if isinstance(detail, str) and detail:
            desc = f"{desc}\nDetail: {detail}"
        hint = getattr(diag, "message_hint", None)
        if isinstance(hint, str) and hint:
            desc = f"{desc}\nHint: {hint}"
        pos_raw = getattr(diag, "statement_position", None)
        position: NotificationPosition | None = None
        if isinstance(pos_raw, str) and pos_raw.isdigit():
            position = NotificationPosition(offset=max(0, int(pos_raw) - 1))
        elif isinstance(pos_raw, int) and not isinstance(pos_raw, bool) and pos_raw > 0:
            position = NotificationPosition(offset=pos_raw - 1)
        return QueryNotification(
            code=code,
            title=severity,
            description=desc,
            severity=severity,
            position=position,
        )

    def _execute_cursor(
        self, cursor: Any, stmt: str, params: Any, *, timeout: float | None = None
    ) -> BridgeResult:
        """Executes a formatted statement on a psycopg cursor and decodes AGE/interval columns."""
        has_adapters = _configure_pg_adapters(cursor)
        notices: list[QueryNotification] = []
        try:
            with self._collect_notices(self.conn, notices), self._track_cancel(timeout):
                if self.read_only:
                    _execute_read_only_statement(self.conn, cursor, stmt, params)
                else:
                    cursor.execute(stmt, params or None)
                summary = QuerySummary(notifications=tuple(notices)) if notices else None
                if cursor.description:
                    cols = [str(d[0]) for d in cursor.description]
                    hints = pg_column_hints_from_description(
                        cursor.description, agtype_oid=self._agtype_oid, streaming=False
                    )
                    rows = cursor.fetchall()
                    decoded = [
                        self._decode_row(cursor, row, convert_timedelta=not has_adapters)
                        for row in rows
                    ]
                    return BridgeResult(
                        [dict(zip(cols, row, strict=False)) for row in decoded],
                        columns=cols,
                        column_hints=hints,
                        summary=summary,
                    )
                return BridgeResult([], columns=(), summary=summary)
        except Exception as exc:
            if (
                getattr(exc, "sqlstate", None) == "25006"
                or type(exc).__name__ == "ReadOnlySqlTransaction"
            ):
                raise wrap_driver_error(
                    exc,
                    code="READ_ONLY_VIOLATION",
                    engine=self._pg_engine_name(),
                    backend="bridge",
                ) from exc
            raise

    def _pg_engine_name(self) -> str:
        dialect = (getattr(self, "dialect", None) or "").lower()
        if dialect in ("age", "apache_age", "postgres_age") or getattr(
            self.conn, "_voyager_age_initialized", False
        ):
            return "age"
        return "postgres"

    def _connected_database(self) -> str | None:
        info = getattr(self.conn, "info", None)
        dbname = getattr(info, "dbname", None) if info is not None else None
        return str(dbname) if isinstance(dbname, str) and dbname else None

    def _validate_pg_options(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
        in_transaction: bool = False,
    ) -> float | None:
        _, to, _, _ = apply_bridge_options(
            self._pg_engine_name(),
            supported=frozenset({"timeout"}),
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            in_transaction=in_transaction,
            fixed_database=self._connected_database(),
        )
        return to

    def _execute_cursor_arrow(
        self, cursor: Any, stmt: str, params: Any, *, timeout: float | None = None
    ) -> Any:
        """Executes a formatted statement on a psycopg cursor and returns a canonical Arrow Table."""
        return records_to_arrow(self._execute_cursor(cursor, stmt, params, timeout=timeout))

    def _execute_cursor_polars(
        self, cursor: Any, stmt: str, params: Any, *, timeout: float | None = None
    ) -> pl.DataFrame:
        """Executes a formatted statement on a psycopg cursor and returns a Polars DataFrame."""
        return records_to_polars(self._execute_cursor(cursor, stmt, params, timeout=timeout))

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
        """Executes query on PostgreSQL and returns a canonical Apache Arrow Table."""
        to = self._validate_pg_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        stmt, params = self._format_pgq_statement(statement, parameters or {})
        with self._read_only_scope(), self.conn.cursor() as cur:
            return self._execute_cursor_arrow(cur, stmt, params, timeout=to)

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
        """Executes query on PostgreSQL."""
        to = self._validate_pg_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        stmt, params = self._format_pgq_statement(statement, parameters or {})
        with self._read_only_scope(), self.conn.cursor() as cur:
            return self._execute_cursor(cur, stmt, params, timeout=to)

    def _open_cursor_stream(
        self,
        connection: Any,
        statement: str,
        parameters: dict[str, Any],
        fetch_size: int,
        on_close: Any = None,
        timeout: float | None = None,
    ) -> GeneratorBridgeStream:
        """Opens a server-side named cursor and returns a chunk-pulling stream."""
        stmt, params = self._format_pgq_statement(statement, parameters)
        cursor = connection.cursor(name=f"voyager_cur_{next(_STREAM_CURSOR_IDS)}", scrollable=False)
        cursor.itersize = fetch_size
        notices: list[QueryNotification] = []
        stream_ref: list[GeneratorBridgeStream] = []

        def _sync_summary() -> None:
            if stream_ref and notices:
                stream_ref[0]._set_summary(QuerySummary(notifications=tuple(notices)))

        try:
            has_adapters = _configure_pg_adapters(cursor)
            with self._collect_notices(connection, notices), self._track_cancel(timeout):
                cursor.execute(stmt, params or None)
            columns = [str(item[0]) for item in cursor.description] if cursor.description else []
            column_hints = pg_column_hints_from_description(
                cursor.description, agtype_oid=self._agtype_oid, streaming=True
            )
        except BaseException:
            cursor.close()
            raise

        def _chunks() -> Any:
            try:
                while True:
                    with self._collect_notices(connection, notices), self._track_cancel(timeout):
                        rows = cursor.fetchmany(fetch_size)
                    if not rows:
                        return
                    decoded = [
                        self._decode_row(cursor, row, convert_timedelta=not has_adapters)
                        for row in rows
                    ]
                    yield BridgeStreamChunk(
                        [dict(zip(columns, row, strict=False)) for row in decoded],
                        columns=columns,
                        column_hints=column_hints,
                    )
            finally:
                _sync_summary()

        def _close() -> None:
            try:
                _sync_summary()
                cursor.close()
            finally:
                if on_close is not None:
                    on_close()

        stream = GeneratorBridgeStream(
            _chunks(),
            columns=columns,
            column_hints=column_hints,
            is_server_streaming=True,
            close_callback=_close,
            gc_callback=on_close,
        )
        stream_ref.append(stream)
        _sync_summary()
        return stream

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
    ) -> Any:
        """Opens a pull-based PostgreSQL/AGE result stream."""
        validate_pagination_parameters(statement, parameters)
        to = self._validate_pg_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        fetch_size = max(1, int(fetch_size))
        if self.read_only:
            return BufferedBridgeStream.from_records(
                self.execute(statement, parameters, timeout=to), fetch_size
            )
        if _pg_uses_server_cursor(self.conn):
            return self._open_cursor_stream(
                self.conn, statement, parameters or {}, fetch_size, timeout=to
            )
        return BufferedBridgeStream.from_records(
            self.execute(statement, parameters, timeout=to), fetch_size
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
        """Executes query and streams to Polars DataFrame using zero-copy extraction."""
        to = self._validate_pg_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        stmt, params = self._format_pgq_statement(statement, parameters or {})
        with self._read_only_scope(), self.conn.cursor() as cur:
            return self._execute_cursor_polars(cur, stmt, params, timeout=to)

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes bulk ingestion plan in PostgreSQL.

        Args:
            plan_or_statement: BulkIngestionPlan or statement string.
            batches: Batch parameter sequence when a statement string is provided.

        Returns:
            BulkExecutionResult metrics.
        """
        if self.read_only:
            raise _bulk_read_only_error()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0
        with self.conn.cursor() as cur:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    batch_data = b.get("batch", [])
                    total_records += len(batch_data)
                    stmt, params = self._format_pgq_statement(statement, b)
                    cur.execute(stmt, params or None)
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    batch_data = batch_item.parameters.get("batch", [])
                    total_records += len(batch_data)
                    stmt, params = self._format_pgq_statement(
                        batch_item.statement, batch_item.parameters
                    )
                    cur.execute(stmt, params or None)
        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    def ping(self) -> bool:
        """Pings PostgreSQL to verify connection liveness."""
        try:
            with self.conn.cursor() as cur:
                cur.execute("SELECT 1")
            return True
        except Exception:
            return False

    def server_info(self) -> ServerInfo:
        """Returns PostgreSQL / Apache AGE server product, version, and protocol metadata."""
        product = "Apache AGE" if self._pg_engine_name() == "age" else "PostgreSQL"
        version: str | None = None
        info = getattr(self.conn, "info", None)
        if info is not None:
            param_status = getattr(info, "parameter_status", None)
            if callable(param_status):
                raw_ver = param_status("server_version")
                if isinstance(raw_ver, str) and raw_ver.strip():
                    version = raw_ver.strip()
            if version is None:
                sv_int = getattr(info, "server_version", None)
                if isinstance(sv_int, int) and not isinstance(sv_int, bool) and sv_int > 0:
                    major, rem = divmod(sv_int, 10000)
                    minor, patch = divmod(rem, 100)
                    version = f"{major}.{minor}.{patch}" if patch else f"{major}.{minor}"
        return ServerInfo(
            product=product,
            version=version,
            protocol_version="3.0",
            agent=None,
        )

    def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> PostgresBridgeTransaction:
        """Begins an explicit PostgreSQL/AGE transaction on the bridge connection."""
        to = self._validate_pg_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        return PostgresBridgeTransaction(self, default_timeout=to)

    def close(self) -> None:
        """Closes connection."""
        if hasattr(self.conn, "close"):
            self.conn.close()


class PostgresBridgeTransaction:
    """Explicit PostgreSQL / Apache AGE transaction holding one connection."""

    def __init__(self, bridge: PostgresBridge, *, default_timeout: float | None = None) -> None:
        """Starts a transaction on the bridge's connection."""
        self._bridge = bridge
        self._default_timeout = default_timeout
        conn = bridge.conn
        setup_postgres_age(conn, force=False, read_only=getattr(bridge, "read_only", False))

        self._original_autocommit = getattr(conn, "autocommit", None)
        if self._original_autocommit is False:
            # Commit any pending work (including AGE setup) and take explicit
            # control of BEGIN/COMMIT so psycopg does not start its own block.
            conn.commit()
            conn.autocommit = True

        try:
            begin_sql = (
                "BEGIN TRANSACTION READ ONLY" if getattr(bridge, "read_only", False) else "BEGIN"
            )
            self._execute_sql(begin_sql, timeout=default_timeout)
        except Exception:
            self._restore_autocommit()
            raise
        self._state = "ACTIVE"
        self._open_stream = False
        self._active_stream: Any = None

    @property
    def state(self) -> str:
        """Returns the lifecycle state ('ACTIVE', 'FAILED', 'COMMITTED', 'ROLLED_BACK')."""
        return self._state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction accepts statements."""
        if self._state != "ACTIVE":
            return False
        conn = self._bridge.conn
        if _pg_connection_closed(conn):
            return False
        status = _pg_transaction_status(conn)
        if status is None:
            return True
        return status in ("INTRANS", "ACTIVE")

    @property
    def supports_savepoints(self) -> bool:
        """PostgreSQL/AGE supports real savepoints."""
        return True

    def ensure_pgq_support(self) -> None:
        """Ensures the PostgreSQL server supports SQL/PGQ (cached on the bridge/connection)."""
        self._bridge.ensure_pgq_support()

    def cancel(self) -> bool:
        """Signals cancellation to active operations on this transaction's connection."""
        if not self.is_active:
            return False
        return self._bridge.cancel()

    def _mark_failed(self) -> None:
        """Marks the transaction aborted after a statement/driver error."""
        self._state = "FAILED"

    def _engine_name(self) -> str:
        """Returns `'age'` for Apache AGE bridges and `'postgres'` otherwise."""
        dialect = (getattr(self._bridge, "dialect", None) or "").lower()
        return "age" if dialect in ("age", "apache_age", "postgres_age") else "postgres"

    def _ensure_executable(self) -> None:
        """Rejects further statements once the transaction has failed."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute query on inactive transaction",
                engine=self._engine_name(),
            )

    def _ensure_no_open_stream(self) -> None:
        """Fails fast when a stream is open on this transaction's connection."""
        if self._open_stream:
            raise _transaction_error(
                "an active stream is open on this transaction; close or exhaust it first",
                engine=self._engine_name(),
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
        """Opens a server-side portal-like named cursor inside this transaction."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        to = self._bridge._validate_pg_options(
            database=database,
            timeout=timeout if timeout is not None else self._default_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            in_transaction=True,
        )
        fetch_size = max(1, int(fetch_size))
        try:
            stream = self._bridge._open_cursor_stream(
                self._bridge.conn,
                statement,
                parameters or {},
                fetch_size,
                on_close=self._clear_open_stream,
                timeout=to,
            )
        except BaseException:
            self._mark_failed()
            raise
        self._open_stream = True
        self._active_stream = stream
        return stream

    def _clear_open_stream(self) -> None:
        """Clears the open-stream fail-fast flag."""
        self._open_stream = False
        self._active_stream = None

    def _restore_autocommit(self) -> None:
        """Restores the connection's original autocommit mode."""
        if self._original_autocommit is not None:
            try:
                self._bridge.conn.autocommit = self._original_autocommit
            except Exception:
                pass

    def _execute_sql(
        self, statement: str, parameters: Sequence[Any] = (), *, timeout: float | None = None
    ) -> str | None:
        """Executes a control statement and returns its command tag."""
        with self._bridge.conn.cursor() as cur:
            with _pg_cancel_timer(self._bridge.conn, timeout, self._engine_name()):
                cur.execute(statement, parameters or None)
            return getattr(cur, "statusmessage", None)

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
        """Executes a statement inside the transaction."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        to = self._bridge._validate_pg_options(
            database=database,
            timeout=timeout if timeout is not None else self._default_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            in_transaction=True,
        )
        stmt, params = self._bridge._format_pgq_statement(statement, parameters or {})
        try:
            with self._bridge.conn.cursor() as cur:
                return self._bridge._execute_cursor(cur, stmt, params, timeout=to)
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
        """Executes a statement and returns a canonical Apache Arrow Table."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        to = self._bridge._validate_pg_options(
            database=database,
            timeout=timeout if timeout is not None else self._default_timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
            in_transaction=True,
        )
        stmt, params = self._bridge._format_pgq_statement(statement, parameters or {})
        try:
            with self._bridge.conn.cursor() as cur:
                return self._bridge._execute_cursor_arrow(cur, stmt, params, timeout=to)
        except BaseException:
            self._mark_failed()
            raise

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
        """Executes a statement and returns a Polars DataFrame."""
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
        """Executes a bulk plan inside the transaction."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0

        try:
            with self._bridge.conn.cursor() as cur:
                if isinstance(plan_or_statement, str):
                    statement = plan_or_statement
                    batch_list = batches or []
                    total_batches = len(batch_list)
                    for b in batch_list:
                        total_records += len(b.get("batch", []))
                        stmt, params = self._bridge._format_pgq_statement(statement, b)
                        if self._bridge.read_only:
                            _execute_read_only_statement(self._bridge.conn, cur, stmt, params)
                        else:
                            cur.execute(stmt, params or None)
                else:
                    statement = plan_or_statement.statement
                    for batch_item in plan_or_statement:
                        total_batches += 1
                        total_records += len(batch_item.parameters.get("batch", []))
                        stmt, params = self._bridge._format_pgq_statement(
                            batch_item.statement, batch_item.parameters
                        )
                        if self._bridge.read_only:
                            _execute_read_only_statement(self._bridge.conn, cur, stmt, params)
                        else:
                            cur.execute(stmt, params or None)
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
        """Commits the transaction."""
        self._ensure_no_open_stream()
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine=self._engine_name(),
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot commit inactive transaction",
                engine=self._engine_name(),
            )
        try:
            status = _pg_transaction_status(self._bridge.conn)
            if status == "INERROR":
                raise _transaction_error(
                    "transaction is aborted; PostgreSQL is in a failed state",
                    engine=self._engine_name(),
                )
            tag = self._execute_sql("COMMIT")
            if tag is not None and tag.upper().startswith("ROLLBACK"):
                raise _transaction_error(
                    "transaction is aborted; PostgreSQL converted COMMIT into ROLLBACK",
                    engine=self._engine_name(),
                )
            self._state = "COMMITTED"
        except BaseException:
            self._mark_failed()
            raise
        finally:
            self._restore_autocommit()

    def rollback(self) -> None:
        """Rolls the transaction back, closing any open stream first."""
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error(
                "Cannot rollback inactive transaction",
                engine=self._engine_name(),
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
            self._execute_sql("ROLLBACK")
            self._state = "ROLLED_BACK"
        except BaseException:
            self._mark_failed()
            raise
        finally:
            self._restore_autocommit()

    def savepoint(self, name: str) -> None:
        """Creates a real SAVEPOINT."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        name = _validate_savepoint_name(name)
        self._execute_sql(f"SAVEPOINT {name}")

    def rollback_to_savepoint(self, name: str) -> None:
        """Rolls back to a real SAVEPOINT, restoring ACTIVE state on success."""
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error(
                "Cannot rollback to savepoint on inactive transaction",
                engine=self._engine_name(),
            )
        self._ensure_no_open_stream()
        name = _validate_savepoint_name(name)
        try:
            self._execute_sql(f"ROLLBACK TO SAVEPOINT {name}")
            self._state = "ACTIVE"
        except BaseException:
            self._mark_failed()
            raise

    def release_savepoint(self, name: str) -> None:
        """Releases a real SAVEPOINT."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        name = _validate_savepoint_name(name)
        self._execute_sql(f"RELEASE SAVEPOINT {name}")


class AsyncPostgresBridge:
    """Asynchronous PostgreSQL driver bridge using asyncio worker threads."""

    def __init__(
        self,
        connection: Any,
        graph_name: str | None = None,
        *,
        dialect: str | None = None,
        read_only: bool = False,
    ) -> None:
        """Initializes AsyncPostgresBridge.

        Args:
            connection: PostgreSQL connection instance.
            graph_name: Optional Apache AGE graph name to target.
            dialect: Optional default query dialect (e.g. ``"age"`` or ``"sql_pgq"``).
            read_only: Enforce PostgreSQL read-only transactions.
        """
        if graph_name is not None:
            validate_graph_name(graph_name)
        self.sync_bridge = PostgresBridge(
            connection, graph_name=graph_name, dialect=dialect, read_only=read_only
        )
        self.conn = connection
        self._conn = connection

    @property
    def read_only(self) -> bool:
        """Whether PostgreSQL read-only transaction enforcement is enabled."""
        return self.sync_bridge.read_only

    @read_only.setter
    def read_only(self, value: bool) -> None:
        self.sync_bridge.read_only = bool(value)

    @property
    def dialect(self) -> str:
        """Default query dialect recorded for this bridge."""
        return self.sync_bridge.dialect

    @property
    def graph_name(self) -> str | None:
        """The configured Apache AGE graph name, or None."""
        return self.sync_bridge.graph_name

    @graph_name.setter
    def graph_name(self, value: str | None) -> None:
        if value is not None:
            validate_graph_name(value)
        self.sync_bridge.graph_name = value

    @property
    def connection(self) -> Any:
        """Returns underlying PostgreSQL connection instance."""
        return self.conn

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
        return await asyncio.to_thread(
            lambda: self.sync_bridge.execute(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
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
        """Opens a PostgreSQL/AGE result stream on a worker thread."""
        stream = await asyncio.to_thread(
            lambda: self.sync_bridge.stream(
                statement,
                parameters,
                fetch_size,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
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
        return await asyncio.to_thread(
            lambda: self.sync_bridge.execute_to_arrow(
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
        """Asynchronously streams query results to Polars DataFrame."""
        return await asyncio.to_thread(
            lambda: self.sync_bridge.execute_to_polars(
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
        """Asynchronously executes bulk ingestion plan."""
        return await asyncio.to_thread(self.sync_bridge.execute_bulk, plan_or_statement, batches)

    async def ping(self) -> bool:
        """Pings PostgreSQL asynchronously to verify connection liveness."""
        return await asyncio.to_thread(self.sync_bridge.ping)

    async def server_info(self) -> ServerInfo:
        """Asynchronously returns PostgreSQL / Apache AGE server info."""
        return self.sync_bridge.server_info()

    async def ensure_pgq_support(self) -> None:
        """Asynchronously ensures the PostgreSQL server supports SQL/PGQ (cached)."""
        await asyncio.to_thread(self.sync_bridge.ensure_pgq_support)

    async def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> AsyncPostgresBridgeTransaction:
        """Begins an explicit PostgreSQL/AGE transaction asynchronously."""
        sync_tx = await asyncio.to_thread(
            lambda: self.sync_bridge.begin_transaction(
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            )
        )
        return AsyncPostgresBridgeTransaction(sync_tx)

    async def close(self) -> None:
        """Closes connection asynchronously."""
        await asyncio.to_thread(self.sync_bridge.close)

    def cancel(self) -> bool:
        """Signals cancellation to active psycopg operations via `Connection.cancel()`."""
        return self.sync_bridge.cancel()


class AsyncPostgresBridgeTransaction:
    """Asynchronous wrapper around a synchronous PostgreSQL/AGE transaction."""

    def __init__(self, transaction: PostgresBridgeTransaction) -> None:
        """Initializes the async transaction wrapper."""
        self._sync = transaction

    @property
    def state(self) -> str:
        """Returns the lifecycle state."""
        return self._sync.state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction accepts statements."""
        return self._sync.is_active

    @property
    def supports_savepoints(self) -> bool:
        """PostgreSQL/AGE supports real savepoints."""
        return True

    async def ensure_pgq_support(self) -> None:
        """Asynchronously ensures the PostgreSQL server supports SQL/PGQ (cached)."""
        await asyncio.to_thread(self._sync.ensure_pgq_support)

    def cancel(self) -> bool:
        """Signals cancellation to active operations on this transaction's connection."""
        return self._sync.cancel()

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
        """Executes a statement inside the transaction."""
        try:
            return await asyncio.to_thread(
                lambda: self._sync.execute(
                    statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                )
            )
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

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
        """Opens a server-side named cursor stream inside the async transaction.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows pulled per batch.
            database: Optional target database override for the stream.
            timeout: Optional timeout in seconds for opening and pulling chunks.
            tx_metadata: Optional metadata dictionary for the stream.
            bookmarks: Optional causal bookmarks waited upon before streaming.

        Returns:
            An async wrapper over the transaction's server-side stream.
        """
        try:
            stream = await asyncio.to_thread(
                lambda: self._sync.stream(
                    statement,
                    parameters,
                    fetch_size,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                )
            )
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise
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
        """Executes a statement and returns a canonical Apache Arrow Table."""
        try:
            return await asyncio.to_thread(
                lambda: self._sync.execute_to_arrow(
                    statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                )
            )
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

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
        """Executes a statement and returns a Polars DataFrame."""
        try:
            return await asyncio.to_thread(
                lambda: self._sync.execute_to_polars(
                    statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                )
            )
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk plan inside the transaction."""
        try:
            return await asyncio.to_thread(self._sync.execute_bulk, plan_or_statement, batches)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def commit(self) -> None:
        """Commits the transaction."""
        try:
            await asyncio.to_thread(self._sync.commit)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def rollback(self) -> None:
        """Rolls the transaction back."""
        try:
            await asyncio.to_thread(self._sync.rollback)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def savepoint(self, name: str) -> None:
        """Creates a real SAVEPOINT."""
        await asyncio.to_thread(self._sync.savepoint, name)

    async def rollback_to_savepoint(self, name: str) -> None:
        """Rolls back to a real SAVEPOINT."""
        await asyncio.to_thread(self._sync.rollback_to_savepoint, name)

    async def release_savepoint(self, name: str) -> None:
        """Releases a real SAVEPOINT."""
        await asyncio.to_thread(self._sync.release_savepoint, name)
