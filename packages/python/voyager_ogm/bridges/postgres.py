"""PostgreSQL and Apache AGE bridge implementations."""

from __future__ import annotations

import asyncio
import datetime
import importlib
import itertools
import json
import threading
import time
from collections.abc import Callable, Generator, Mapping, Sequence
from contextlib import contextmanager
from typing import Any

import polars as pl

from voyager_ogm._voyager_rs import (
    ensure_pg_statement_terminated,
    pg_has_multiple_statements,
    pgq_unavailable_guidance,
    rewrite_pg_placeholders,
)
from voyager_ogm.agtype import decode_agtype
from voyager_ogm.bridges._governance import enforce_postgres_read_only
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
    validate_call_options,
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


_PG_TEXT_SCALAR_OIDS = frozenset({26, 650, 869})
_PG_TEXT_ARRAY_OIDS = frozenset({651, 1028, 1041})
_PG_TEXT_LOADER_TYPES = ("inet", "cidr", "oid")
_PG_CANCEL_TIMEOUT = 5.0


class _PgCancelToken:
    """Cancellation state for one PostgreSQL bridge operation."""

    __slots__ = ("lock", "event", "state", "cancel_sent", "cancel_done")

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.event = threading.Event()
        self.state = "pending"
        self.cancel_sent = False
        self.cancel_done = threading.Event()


def _pg_is_query_canceled(exc: BaseException | None) -> bool:
    """Returns whether an exception is PostgreSQL's query-canceled error."""
    if exc is None:
        return False
    if getattr(exc, "sqlstate", None) == "57014" or getattr(exc, "pgcode", None) == "57014":
        return True
    return type(exc).__name__ in ("QueryCanceled", "QueryCanceledError")


async def _run_pg_async_cancelable(fn: Callable[[], Any], bridge: Any) -> Any:
    """Runs blocking psycopg work off-loop and cancels the server query on task cancellation."""
    loop = asyncio.get_running_loop()
    token = bridge._new_cancel_token()
    started = threading.Event()

    def _worker() -> Any:
        started.set()
        try:
            with bridge._operation_scope(token):
                return fn()
        finally:
            bridge._release_cancel_token(token)

    try:
        worker = loop.run_in_executor(None, _worker)
    except BaseException:
        bridge._release_cancel_token(token)
        raise

    def _release_unstarted(_future: Any) -> None:
        if not started.is_set():
            bridge._release_cancel_token(token)

    worker.add_done_callback(_release_unstarted)
    try:
        return await asyncio.shield(worker)
    except asyncio.CancelledError:
        try:
            _, send_cancel, in_flight = bridge._mark_cancel_token(token)
        except Exception:
            send_cancel, in_flight = False, False
        cancel_timed_out = False
        if send_cancel:
            try:
                cancel_future = loop.run_in_executor(None, bridge._complete_server_cancel, token)
            except BaseException:
                token.cancel_done.set()
            else:
                try:
                    await asyncio.wait_for(
                        asyncio.shield(cancel_future), timeout=_PG_CANCEL_TIMEOUT
                    )
                except TimeoutError:
                    cancel_timed_out = True
                except asyncio.CancelledError:
                    pass
                except Exception:
                    pass
        if cancel_timed_out:
            bridge._release_cancel_token(token)
            raise
        if not started.is_set():
            worker.cancel()
        elif in_flight and not worker.done():
            deadline = loop.time() + _PG_CANCEL_TIMEOUT
            while not worker.done():
                remaining = deadline - loop.time()
                if remaining <= 0:
                    break
                try:
                    await asyncio.wait_for(asyncio.shield(worker), timeout=remaining)
                    break
                except TimeoutError:
                    break
                except asyncio.CancelledError:
                    continue
                except BaseException:
                    break
        bridge._release_cancel_token(token)
        raise
    finally:
        if not started.is_set() and worker.done():
            bridge._release_cancel_token(token)


def _stringify_pg_text_array(value: Any) -> Any:
    """Converts a decoded PostgreSQL text-like array into plain strings."""
    if value is None:
        return None
    if isinstance(value, list):
        return [_stringify_pg_text_array(item) for item in value]
    return value if isinstance(value, str) else str(value)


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
    Drivers without the accessor default to the modern ``on`` setting. The
    accessor found on first use is cached on the connection, so a hot statement
    does not rebuild the ``getattr`` chain, but the value is still read on every
    call because a later ``SET standard_conforming_strings`` changes it.
    """
    getter = getattr(conn, "_voyager_scs_getter", None)
    if getter is None:
        getter = _pg_standard_conforming_strings_getter(conn)
        if getter is not None:
            try:
                conn._voyager_scs_getter = getter
            except Exception:
                pass
    value = _pg_read_parameter_status(getter, "standard_conforming_strings")
    if value is None:
        # A cached accessor can start failing on a broken or closing connection.
        # Try the other parameter-status accessor once before assuming `on`.
        fallback = _pg_parameter_status_fallback(conn)
        if fallback is not None and fallback is not getter:
            value = _pg_read_parameter_status(fallback, "standard_conforming_strings")
    if value is not None:
        return str(value).strip().lower() != "off"
    return True


def _pg_read_parameter_status(getter: Any, name: str) -> Any:
    """Reads one parameter status, returning ``None`` when the accessor fails."""
    if getter is None:
        return None
    try:
        return getter(name)
    except Exception:
        return None


def _pg_parameter_status_fallback(conn: Any) -> Any:
    """Returns the connection's ``info.parameter_status`` accessor, if any."""
    info = getattr(conn, "info", None)
    fallback = getattr(info, "parameter_status", None)
    return fallback if callable(fallback) else None


def _pg_standard_conforming_strings_getter(conn: Any) -> Any:
    """Returns the cheapest accessor for the connection's parameter status."""
    legacy_getter = getattr(conn, "get_parameter_status", None)
    if callable(legacy_getter):
        return legacy_getter
    info = getattr(conn, "info", None)
    info_getter = getattr(info, "parameter_status", None)
    if callable(info_getter):
        return info_getter
    return None


def _pg_has_multiple_statements(statement: str, standard_conforming_strings: bool = True) -> bool:
    """Returns whether ``statement`` holds more than one top-level SQL command."""
    return pg_has_multiple_statements(statement, standard_conforming_strings)


def _execute_read_only_statement(
    conn: Any, cursor: Any, stmt: str, params: Any, *, engine: str = "postgres"
) -> None:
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
    standard_conforming_strings = _pg_standard_conforming_strings(conn)
    ensure_pg_statement_terminated(stmt, standard_conforming_strings, engine=engine)
    enforce_postgres_read_only(
        stmt,
        engine=engine,
        standard_conforming_strings=standard_conforming_strings,
    )
    if hasattr(conn, "pgconn"):
        if getattr(conn, "prepare_threshold", 0) is None:
            with conn.pipeline():
                cursor.execute(stmt, params or None)
        else:
            cursor.execute(stmt, params or None, prepare=True)
        return
    # psycopg2 only speaks the simple protocol, so a top-level semicolon is the
    # only way to run several statements in one call.
    if _pg_has_multiple_statements(stmt, standard_conforming_strings):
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

    Executes ``LOAD 'age'; SET search_path = ag_catalog, "$user", public;``.
    If ``force`` is True (e.g. for ``age://`` schemes), the setup runs unconditionally and raises on failure.
    If ``force`` is False (e.g. for ``postgresql://`` schemes or user-supplied connections), it first verifies
    whether the ``'age'`` extension is installed via ``SELECT 1 FROM pg_extension WHERE extname = 'age'``;
    if the extension is absent, plain PostgreSQL remains untouched. When ``read_only``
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


_PG_PLAIN_PARAMETER_TYPES = (
    int,
    float,
    str,
    bool,
    bytes,
    type(None),
    datetime.date,
    datetime.datetime,
    datetime.time,
    datetime.timedelta,
    Duration,
)

# Upper bound on cached statement rewrites per bridge; compiled queries repeat,
# while ad-hoc SQL does not, so a small cache covers the hot path.
_PG_FORMAT_CACHE_LIMIT = 256


def _encode_pg_parameter(value: Any, *, force_json: bool) -> Any:
    """Chooses the PostgreSQL parameter encoding for one value.

    The rule matches psycopg: ``Json(...)`` wrappers and
    maps bind as ``jsonb``; an explicit ``::json``/``::jsonb`` cast forces
    containers and non-string scalars into one JSON document (including empty
    and nested lists, so ``[]`` becomes ``[]``, never ``{}``), while ``None``
    stays SQL ``NULL`` and a plain string stays text for the server to parse as
    JSON (so invalid JSON text raises the server's error), matching psycopg.
    Without a cast a list stays a SQL array: a list of dicts becomes
    ``jsonb[]``, a list of scalars a typed array, and nested lists a
    multidimensional array. An empty list therefore remains an empty array
    literal for array-typed slots.
    """
    explicit, unwrapped = unwrap_json_marker(value)
    if explicit:
        return _pg_json_adapter(unwrapped)
    if force_json:
        if unwrapped is None or isinstance(unwrapped, str):
            return unwrapped
        return _pg_json_adapter(unwrapped)
    if isinstance(unwrapped, Mapping):
        return _pg_json_adapter(unwrapped)
    if isinstance(value, (list, tuple)):
        # Use the original list so nested ``Json(...)`` markers keep their JSON
        # element type instead of being flattened by ``unwrap_json_marker``.
        return _encode_pg_array_element(value)
    return unwrapped


def format_pg_statement_for_psycopg(
    statement: str,
    parameters: Mapping[str, Any],
    *,
    dialect: str,
    engine: str,
    standard_conforming_strings: bool = True,
    cache: dict[tuple[str, bool], tuple[str, str, list[tuple[str, bool]]]] | None = None,
) -> tuple[str, str, tuple[str] | list[object] | None]:
    """Formats a PostgreSQL statement and its parameters for a psycopg cursor.

    Returns ``(mode, query_text, params)``, where ``mode`` is ``"age"`` for an
    Apache AGE ``cypher(...)`` call whose agtype parameter map is bound through
    one outer ``%s``, ``"named"`` for ``$name`` placeholders rewritten to
    ``%s``, or ``"none"`` when nothing binds. ``params`` is ``None`` when nothing
    binds, which is the value psycopg needs for text that contains a literal
    ``%``. This is the single implementation shared by :class:`PostgresBridge`
    and :meth:`voyager_ogm.query.CompiledQuery.for_psycopg`, so both hand
    psycopg the same text and parameters. ``standard_conforming_strings`` must
    match the connection that will execute the text; callers without a
    connection use the PostgreSQL default ``on``.
    """
    validate_pagination_parameters(statement, parameters, dialect=dialect)
    cache_key = (statement, standard_conforming_strings)
    cached = cache.get(cache_key) if cache is not None else None
    if cached is not None and any(name not in parameters for name, _force_json in cached[2]):
        cached = None
    if cached is None:
        cached = rewrite_pg_placeholders(
            statement,
            parameters,
            standard_conforming_strings,
            engine=engine,
        )
        if cache is not None:
            if len(cache) >= _PG_FORMAT_CACHE_LIMIT:
                cache.clear()
            cache[cache_key] = cached
    mode, stmt, bound = cached
    if mode == "age":
        return mode, stmt, (json.dumps(strip_json_markers(parameters)),)
    if mode == "none":
        return mode, statement, None
    ordered_params: list[Any] = []
    for name, force_json in bound:
        value = parameters[name]
        # Scalar values bind unchanged; skip the wrapper and its Mapping
        # probe on the common case. ``Json`` markers, mappings, and
        # sequences still take the full encoder.
        if not force_json and type(value) in _PG_PLAIN_PARAMETER_TYPES:
            ordered_params.append(value)
        else:
            ordered_params.append(_encode_pg_parameter(value, force_json=force_json))
    return mode, stmt, ordered_params


def _configure_pg_adapters(cursor: Any) -> bool:
    """Registers per-cursor interval/text loaders and the ``Duration`` dumper on psycopg 3 cursors."""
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

    class _VoyagerTextLoader(Loader):
        def load(self, data: Any) -> str:
            return bytes(data).decode("utf-8", errors="replace")

    adapters.register_loader("interval", _VoyagerIntervalLoader)
    adapters.register_dumper(Duration, _VoyagerDurationDumper)
    for type_name in _PG_TEXT_LOADER_TYPES:
        adapters.register_loader(type_name, _VoyagerTextLoader)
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
        query_timeout: float | None = None,
    ) -> None:
        """Initializes PostgresBridge.

        Args:
            connection: PostgreSQL connection instance (e.g. psycopg.Connection).
            graph_name: Optional Apache AGE graph name to target.
            dialect: Optional default query dialect (e.g. ``"age"`` or ``"sql_pgq"``).
                When omitted, defaults to ``"age"`` if AGE initialization succeeded on
                ``connection`` and ``"sql_pgq"`` otherwise.
            read_only: Begin read-only transactions and reject writes on every statement.
            query_timeout: Optional default per-call timeout in seconds (e.g. from URI
                ``?query_timeout=``). Explicit per-call ``timeout`` wins.
        """
        _, clean_qt, _, _ = validate_call_options(timeout=query_timeout)
        if graph_name is not None:
            if dialect is not None:
                validate_graph_name(graph_name, dialect=dialect)
            else:
                # Reject names invalid under every supported rule before touching
                # the connection; the resolved dialect rule is enforced below.
                try:
                    validate_graph_name(graph_name)
                except VoyagerInputValueError as default_error:
                    try:
                        validate_graph_name(graph_name, dialect="age")
                    except VoyagerInputValueError:
                        raise default_error from None
        self.conn = connection
        self._conn = connection
        self._graph_name: str | None = None
        self.read_only = bool(read_only)
        self.query_timeout: float | None = clean_qt
        if self.read_only:
            _pg_require_read_only_caller_connection(self.conn)
        setup_postgres_age(self.conn, force=False, read_only=self.read_only)
        is_age_initialized = getattr(self.conn, "_voyager_age_initialized", False) is True
        self.dialect: str = (
            dialect if dialect is not None else ("age" if is_age_initialized else "sql_pgq")
        )
        self.graph_name = graph_name
        if is_age_initialized and self.read_only:
            with _pg_read_only_setup_scope(self.conn):
                self._agtype_oid = _postgres_agtype_oid(self.conn)
        else:
            self._agtype_oid = _postgres_agtype_oid(self.conn) if is_age_initialized else None
        self._cancel_lock = threading.Lock()
        self._active_cancel_tokens: list[_PgCancelToken] = []
        self._cancel_thread_state = threading.local()
        # Compiled statement text repeats across executions; the rewrite result
        # depends only on the text and the GUC. The referenced names are cached
        # with it so a hit can still refuse a map that lost one of them, and the
        # check costs one lookup per placeholder rather than one per key.
        self._pg_format_cache: dict[tuple[str, bool], tuple[str, str, list[tuple[str, bool]]]] = {}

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

    def _new_cancel_token(self) -> _PgCancelToken:
        """Registers one operation token before its worker can start."""
        token = _PgCancelToken()
        with self._cancel_lock:
            self._active_cancel_tokens.append(token)
        return token

    def _release_cancel_token(self, token: _PgCancelToken) -> None:
        """Marks an operation token finished and removes it from active tracking."""
        with token.lock:
            token.state = "finished"
        with self._cancel_lock:
            try:
                self._active_cancel_tokens.remove(token)
            except ValueError:
                pass

    @contextmanager
    def _operation_scope(
        self, token: _PgCancelToken | None = None
    ) -> Generator[_PgCancelToken, None, None]:
        """Binds a cancellation token for this thread, registering it when needed."""
        if token is None:
            token = getattr(self._cancel_thread_state, "token", None)
        created = False
        if token is None:
            token = self._new_cancel_token()
            created = True
        previous = getattr(self._cancel_thread_state, "token", None)
        self._cancel_thread_state.token = token
        try:
            yield token
        finally:
            self._cancel_thread_state.token = previous
            if created:
                self._release_cancel_token(token)

    @contextmanager
    def _cancel_operation(self, timeout: float | None) -> Generator[_PgCancelToken, None, None]:
        """Tracks one bridge operation and maps cancellation errors to CANCELLED."""
        engine = self._pg_engine_name()
        with self._operation_scope() as token:
            try:
                yield token
            except Exception as exc:
                if token.event.is_set() and getattr(exc, "code", None) not in (
                    "TIMEOUT",
                    "CANCELLED",
                ):
                    raise wrap_driver_error(
                        exc, code="CANCELLED", engine=engine, backend="bridge"
                    ) from exc
                raise

    @contextmanager
    def _io_guard(
        self, token: _PgCancelToken, timeout: float | None
    ) -> Generator[None, None, None]:
        """Marks server I/O in flight and drains any stale cancel before reuse."""
        engine = self._pg_engine_name()
        with _pg_cancel_timer(self.conn, timeout, engine):
            with token.lock:
                if token.event.is_set():
                    raise VoyagerRuntimeError(
                        "operation cancelled by cancel()",
                        code="CANCELLED",
                        context={"engine": engine, "backend": "bridge"},
                    )
                token.state = "in_flight"
            error: BaseException | None = None
            normal = False
            try:
                yield
                normal = True
            except BaseException as exc:
                error = exc
                raise
            finally:
                with token.lock:
                    token.state = "pending"
                    cancel_sent = token.cancel_sent
                if cancel_sent:
                    token.cancel_done.wait(timeout=_PG_CANCEL_TIMEOUT)
                    if normal or not _pg_is_query_canceled(error):
                        self._drain_stale_cancel()

    def _send_server_cancel(self) -> None:
        """Sends a server cancellation, waiting for PostgreSQL when libpq supports it."""
        cancel_safe = getattr(self.conn, "cancel_safe", None)
        if callable(cancel_safe):
            cancel_safe(timeout=_PG_CANCEL_TIMEOUT)
            return
        cancel_fn = getattr(self.conn, "cancel", None)
        if callable(cancel_fn):
            cancel_fn()

    def _complete_server_cancel(self, token: _PgCancelToken) -> None:
        """Sends the server cancel and signals that it finished, even on error."""
        try:
            self._send_server_cancel()
        finally:
            token.cancel_done.set()

    def _drain_stale_cancel(self) -> None:
        """Runs a harmless statement to absorb a cancel request that missed its query."""
        for _ in range(3):
            try:
                with self.conn.cursor() as cur:
                    cur.execute("SELECT 1")
                return
            except Exception as exc:
                if _pg_is_query_canceled(exc):
                    continue
                return

    def _mark_cancel_token(self, token: _PgCancelToken) -> tuple[bool, bool, bool]:
        """Flags cancellation and reports whether to send a server cancel and I/O state."""
        with token.lock:
            if token.state == "finished":
                return False, False, False
            token.event.set()
            if token.state != "in_flight":
                return True, False, False
            send_cancel = not token.cancel_sent
            if send_cancel:
                token.cancel_sent = True
                token.cancel_done.clear()
            return True, send_cancel, True

    def _request_cancel_token(self, token: _PgCancelToken) -> bool:
        """Requests cancellation for one operation, sending server cancel only if in flight."""
        triggered, send_cancel, _ = self._mark_cancel_token(token)
        if send_cancel:
            self._complete_server_cancel(token)
        return triggered

    @contextmanager
    def _track_cancel(self, timeout: float | None) -> Generator[threading.Event, None, None]:
        """Tracks an in-flight psycopg operation so `cancel()` can abort it cleanly."""
        with self._cancel_operation(timeout) as token:
            with self._io_guard(token, timeout):
                yield token.event

    def cancel(self) -> bool:
        """Signals cancellation to active psycopg operations on this bridge's connection."""
        with self._cancel_lock:
            tokens = list(self._active_cancel_tokens)
        if not tokens:
            return False
        triggered = False
        for token in tokens:
            if self._request_cancel_token(token):
                triggered = True
        return triggered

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

    def _pg_decode_plan(
        self, description: Sequence[Any] | None
    ) -> tuple[list[int], list[int], list[int]]:
        """Classifies result columns once per cursor for agtype and text-like OIDs."""
        agtype_indices: list[int] = []
        text_indices: list[int] = []
        text_array_indices: list[int] = []
        if self._agtype_oid is not None and description:
            agtype_indices = [
                index
                for index, item in enumerate(description)
                if _description_type_oid(item) == self._agtype_oid
            ]
        if description:
            for index, item in enumerate(description):
                if index in agtype_indices:
                    continue
                type_oid = _description_type_oid(item)
                if type_oid in _PG_TEXT_SCALAR_OIDS:
                    text_indices.append(index)
                elif type_oid in _PG_TEXT_ARRAY_OIDS:
                    text_array_indices.append(index)
        return agtype_indices, text_indices, text_array_indices

    def _decode_row(
        self,
        cursor: Any,
        row: Sequence[Any],
        *,
        convert_timedelta: bool = False,
        decode_plan: tuple[list[int], list[int], list[int]] | None = None,
    ) -> tuple[Any, ...]:
        """Decodes PostgreSQL agtype, text-like and fallback interval columns."""
        if decode_plan is None:
            decode_plan = self._pg_decode_plan(cursor.description)
        agtype_indices, text_indices, text_array_indices = decode_plan
        if (
            not agtype_indices
            and not text_indices
            and not text_array_indices
            and not convert_timedelta
        ):
            return tuple(row)
        decoded = list(row)
        for index in agtype_indices:
            if index < len(decoded) and decoded[index] is not None:
                decoded[index] = decode_agtype(decoded[index])
        for index in text_indices:
            if (
                index < len(decoded)
                and decoded[index] is not None
                and not isinstance(decoded[index], str)
            ):
                decoded[index] = str(decoded[index])
        for index in text_array_indices:
            if index < len(decoded) and decoded[index] is not None:
                decoded[index] = _stringify_pg_text_array(decoded[index])
        if convert_timedelta:
            for index, val in enumerate(decoded):
                if index not in agtype_indices:
                    decoded[index] = _normalize_pg_fallback_value(val)
        return tuple(decoded)

    @property
    def graph_name(self) -> str | None:
        """The configured graph name, or None."""
        return self._graph_name

    @graph_name.setter
    def graph_name(self, value: str | None) -> None:
        if value is not None:
            validate_graph_name(value, dialect=self.dialect)
        self._graph_name = value

    @property
    def connection(self) -> Any:
        """Returns underlying PostgreSQL connection instance."""
        return self.conn

    def _format_pgq_statement(
        self, statement: str, parameters: dict[str, Any]
    ) -> tuple[str, tuple[str] | list[object] | None]:
        """Formats statement and parameters for PostgreSQL execution."""
        mode, stmt, params = format_pg_statement_for_psycopg(
            statement,
            parameters,
            dialect=self.dialect,
            engine=self._pg_engine_name(),
            standard_conforming_strings=_pg_standard_conforming_strings(self.conn),
            cache=self._pg_format_cache,
        )
        if mode == "age":
            if not getattr(self.conn, "_voyager_age_initialized", False):
                setup_postgres_age(self.conn, force=True, read_only=self.read_only)
        return stmt, params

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
                    _execute_read_only_statement(
                        self.conn, cursor, stmt, params, engine=self._pg_engine_name()
                    )
                else:
                    cursor.execute(stmt, params or None)
                summary = QuerySummary(notifications=tuple(notices)) if notices else None
                if cursor.description:
                    cols = [str(d[0]) for d in cursor.description]
                    hints = pg_column_hints_from_description(
                        cursor.description, agtype_oid=self._agtype_oid, streaming=False
                    )
                    decode_plan = self._pg_decode_plan(cursor.description)
                    rows = cursor.fetchall()
                    decoded = [
                        self._decode_row(
                            cursor,
                            row,
                            convert_timedelta=not has_adapters,
                            decode_plan=decode_plan,
                        )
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
        effective_timeout = timeout if timeout is not None else self.query_timeout
        _, to, _, _ = apply_bridge_options(
            self._pg_engine_name(),
            supported=frozenset({"timeout"}),
            database=database,
            timeout=effective_timeout,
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

    def _enforce_read_only(self, statement: str) -> None:
        """Applies PostgreSQL/AGE read-only statement policy before connection calls."""
        if self.read_only:
            enforce_postgres_read_only(
                statement,
                engine=self._pg_engine_name(),
                standard_conforming_strings=_pg_standard_conforming_strings(self.conn),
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
        """Executes query on PostgreSQL and returns a canonical Apache Arrow Table."""
        to = self._validate_pg_options(
            database=database, timeout=timeout, tx_metadata=tx_metadata, bookmarks=bookmarks
        )
        self._enforce_read_only(statement)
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
        self._enforce_read_only(statement)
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
        self._enforce_read_only(statement)
        stmt, params = self._format_pgq_statement(statement, parameters)
        self._enforce_read_only(stmt)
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
            decode_plan = self._pg_decode_plan(cursor.description)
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
                        self._decode_row(
                            cursor,
                            row,
                            convert_timedelta=not has_adapters,
                            decode_plan=decode_plan,
                        )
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
        validate_pagination_parameters(statement, parameters, dialect=self.dialect)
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
        self._enforce_read_only(statement)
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
        with self._cancel_operation(None) as token, self.conn.cursor() as cur:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    batch_data = b.get("batch", [])
                    total_records += len(batch_data)
                    stmt, params = self._format_pgq_statement(statement, b)
                    with self._io_guard(token, None):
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
                    with self._io_guard(token, None):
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
        self._bridge._enforce_read_only(statement)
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
        self._bridge._enforce_read_only(statement)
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
            with self._bridge._cancel_operation(None) as token, self._bridge.conn.cursor() as cur:
                if isinstance(plan_or_statement, str):
                    statement = plan_or_statement
                    batch_list = batches or []
                    total_batches = len(batch_list)
                    for b in batch_list:
                        total_records += len(b.get("batch", []))
                        stmt, params = self._bridge._format_pgq_statement(statement, b)
                        with self._bridge._io_guard(token, None):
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
                        with self._bridge._io_guard(token, None):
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
        """Creates a real SAVEPOINT, marking the transaction FAILED on error."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        name = _validate_savepoint_name(name)
        try:
            self._execute_sql(f"SAVEPOINT {name}")
        except BaseException:
            self._mark_failed()
            raise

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
        """Releases a real SAVEPOINT, marking the transaction FAILED on error."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        name = _validate_savepoint_name(name)
        try:
            self._execute_sql(f"RELEASE SAVEPOINT {name}")
        except BaseException:
            self._mark_failed()
            raise


class AsyncPostgresBridge:
    """Asynchronous PostgreSQL driver bridge using asyncio worker threads."""

    def __init__(
        self,
        connection: Any,
        graph_name: str | None = None,
        *,
        dialect: str | None = None,
        read_only: bool = False,
        query_timeout: float | None = None,
    ) -> None:
        """Initializes AsyncPostgresBridge.

        Args:
            connection: PostgreSQL connection instance.
            graph_name: Optional Apache AGE graph name to target.
            dialect: Optional default query dialect (e.g. ``"age"`` or ``"sql_pgq"``).
            read_only: Enforce PostgreSQL read-only transactions.
            query_timeout: Optional default per-call timeout in seconds (e.g. from URI
                ``?query_timeout=``). Explicit per-call ``timeout`` wins.
        """
        self.sync_bridge = PostgresBridge(
            connection,
            graph_name=graph_name,
            dialect=dialect,
            read_only=read_only,
            query_timeout=query_timeout,
        )
        self.conn = connection
        self._conn = connection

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
            validate_graph_name(value, dialect=self.dialect)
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
        return await _run_pg_async_cancelable(
            lambda: self.sync_bridge.execute(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            self.sync_bridge,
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
        stream = await _run_pg_async_cancelable(
            lambda: self.sync_bridge.stream(
                statement,
                parameters,
                fetch_size,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            self.sync_bridge,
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
        return await _run_pg_async_cancelable(
            lambda: self.sync_bridge.execute_to_arrow(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            self.sync_bridge,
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
        return await _run_pg_async_cancelable(
            lambda: self.sync_bridge.execute_to_polars(
                statement,
                parameters,
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
            ),
            self.sync_bridge,
        )

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Asynchronously executes bulk ingestion plan."""
        return await _run_pg_async_cancelable(
            lambda: self.sync_bridge.execute_bulk(plan_or_statement, batches),
            self.sync_bridge,
        )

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
        """Signals cancellation to active psycopg operations on this bridge's connection."""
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
            return await _run_pg_async_cancelable(
                lambda: self._sync.execute(
                    statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                ),
                self._sync._bridge,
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
            stream = await _run_pg_async_cancelable(
                lambda: self._sync.stream(
                    statement,
                    parameters,
                    fetch_size,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                ),
                self._sync._bridge,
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
            return await _run_pg_async_cancelable(
                lambda: self._sync.execute_to_arrow(
                    statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                ),
                self._sync._bridge,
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
            return await _run_pg_async_cancelable(
                lambda: self._sync.execute_to_polars(
                    statement,
                    parameters,
                    database=database,
                    timeout=timeout,
                    tx_metadata=tx_metadata,
                    bookmarks=bookmarks,
                ),
                self._sync._bridge,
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
            return await _run_pg_async_cancelable(
                lambda: self._sync.execute_bulk(plan_or_statement, batches), self._sync._bridge
            )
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
