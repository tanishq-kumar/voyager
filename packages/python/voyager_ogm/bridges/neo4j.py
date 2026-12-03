"""Neo4j and Memgraph Bolt bridge implementations."""

from __future__ import annotations

import datetime
import inspect
import time
import uuid
from collections.abc import Mapping, Sequence
from typing import Any, LiteralString, cast

import polars as pl

from voyager_ogm.bridges.base import (
    AsyncBridgeStream,
    BridgeResult,
    BridgeStreamChunk,
    BulkExecutionResult,
    GeneratorBridgeStream,
    _infer_record_columns,
    apply_bridge_options,
    validate_pagination_parameters,
)
from voyager_ogm.codecs import (
    arrow_table_to_polars,
    normalize_uuid,
    records_to_arrow,
    zoneinfo_key,
)
from voyager_ogm.entities import convert_driver_value
from voyager_ogm.errors import _transaction_error, wrap_driver_error
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.types import Duration, Json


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


def _bolt_bridge_result(keys: tuple[str, ...], records: list[dict[str, Any]]) -> BridgeResult:
    """Packages Bolt records with driver keys, falling back to first-row keys for test doubles."""
    cols = keys if keys else _infer_record_columns(records)
    return BridgeResult(records, columns=cols)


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
    validate_pagination_parameters(statement, parameters)
    query_arg = _build_neo4j_query(statement, tx_metadata=tx_metadata, timeout=timeout)
    try:
        result = runner(query_arg, _adapt_bolt_parameters(parameters or {}))
        keys = _bolt_result_keys(result)
        records = [_normalize_bolt_record(record) for record in result]
        return _bolt_bridge_result(keys, records)
    except Exception as exc:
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
    validate_pagination_parameters(statement, parameters)
    query_arg = _build_neo4j_query(statement, tx_metadata=tx_metadata, timeout=timeout)
    try:
        result = await runner(query_arg, _adapt_bolt_parameters(parameters or {}))
        keys = _bolt_result_keys(result)
        if hasattr(result, "__aiter__"):
            records = [_normalize_bolt_record(record) async for record in result]
            return _bolt_bridge_result(keys, records)
        raw = await result.data()
        return _bolt_bridge_result(keys, [_normalize_bolt_record(r) for r in raw])
    except Exception as exc:
        if timeout is not None and _is_bolt_timeout_exception(exc):
            raise wrap_driver_error(exc, code="TIMEOUT", engine=engine, backend="bridge") from exc
        raise


def _resolve_bolt_engine(engine: str | None = None, dialect: str | None = None) -> str:
    """Resolves `'memgraph'` vs `'neo4j'` from an explicit engine or dialect name."""
    if isinstance(engine, str) and engine.lower() == "memgraph":
        return "memgraph"
    if isinstance(dialect, str) and dialect.lower() == "memgraph":
        return "memgraph"
    return "neo4j"


class Neo4jBoltBridge:
    """Synchronous Neo4j / Memgraph Bolt protocol driver bridge."""

    def __init__(
        self,
        driver: Any,
        database: str | None = None,
        *,
        engine: str | None = None,
    ) -> None:
        """Initializes Neo4jBoltBridge.

        Args:
            driver: Neo4j driver instance.
            database: Optional target database name.
            engine: Optional Bolt engine name (``'neo4j'`` or ``'memgraph'``).
        """
        self.driver = driver
        self.database = database
        self.engine = _resolve_bolt_engine(engine)

    def _engine_name(self) -> str:
        """Returns `'memgraph'` for Memgraph Bolt bridges and `'neo4j'` otherwise."""
        return _resolve_bolt_engine(getattr(self, "engine", None), getattr(self, "dialect", None))

    def _bolt_option_policy(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
        engine = self._engine_name()
        if engine == "memgraph":
            return apply_bridge_options(
                engine,
                supported=frozenset({"timeout", "tx_metadata"}),
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
                fixed_database="memgraph",
            )
        return apply_bridge_options(
            engine,
            supported=frozenset({"database", "timeout", "tx_metadata", "bookmarks"}),
            database=database,
            timeout=timeout,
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
        """Executes a Cypher statement over Neo4j Bolt session."""
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db:
            session_kwargs["database"] = effective_db
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None:
            session_kwargs["bookmarks"] = bms_config
        with self.driver.session(**session_kwargs) as session:
            return _bolt_execute(
                session.run,
                statement,
                parameters,
                tx_metadata=meta,
                timeout=to,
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
        """Opens a pull-based server-side Bolt stream over a leased driver session."""
        validate_pagination_parameters(statement, parameters)
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        fetch_size = max(1, int(fetch_size))
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db:
            session_kwargs["database"] = effective_db
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None:
            session_kwargs["bookmarks"] = bms_config
        session = self.driver.session(fetch_size=fetch_size, **session_kwargs)
        query_arg = _build_neo4j_query(statement, tx_metadata=meta, timeout=to)
        try:
            result = session.run(query_arg, _adapt_bolt_parameters(parameters or {}))
        except BaseException as exc:
            session.close()
            if to is not None and _is_bolt_timeout_exception(exc):
                raise wrap_driver_error(
                    exc, code="TIMEOUT", engine=self._engine_name(), backend="bridge"
                ) from exc
            raise

        columns = _bolt_result_keys(result)
        engine = self._engine_name()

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
            except Exception as exc:
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise

        return GeneratorBridgeStream(
            _chunks(),
            columns=columns,
            is_server_streaming=True,
            close_callback=session.close,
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
        """Executes bulk batch ingestion over Bolt protocol.

        Args:
            plan_or_statement: BulkIngestionPlan or query statement.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult summary.
        """
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0
        session_kwargs = {"database": self.database} if self.database else {}

        with self.driver.session(**session_kwargs) as session:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    batch_data = b.get("batch", [])
                    total_records += len(batch_data)
                    session.run(statement, _adapt_bolt_parameters(b))
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    batch_data = batch_item.parameters.get("batch", [])
                    total_records += len(batch_data)
                    session.run(batch_item.statement, _adapt_bolt_parameters(batch_item.parameters))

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

    def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> Neo4jBoltTransaction:
        """Begins an explicit Bolt transaction and leases one driver session."""
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        effective_db = db if db is not None else self.database
        return Neo4jBoltTransaction(
            self.driver,
            effective_db,
            engine=self._engine_name(),
            timeout=to,
            tx_metadata=meta,
            bookmarks=bms,
        )

    def close(self) -> None:
        """Closes the underlying driver."""
        if hasattr(self.driver, "close"):
            self.driver.close()


class Neo4jBoltTransaction:
    """Explicit Bolt transaction holding one Neo4j/Memgraph driver session."""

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
    ) -> None:
        self._engine = _resolve_bolt_engine(engine)
        self._database = database
        self._timeout = timeout
        session_kwargs: dict[str, Any] = {}
        if database:
            session_kwargs["database"] = database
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
        validate_pagination_parameters(statement, parameters)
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

        def _chunks() -> Any:
            buffer: list[dict[str, Any]] = []
            for record in result:
                buffer.append(_normalize_bolt_record(record))
                if len(buffer) >= fetch_size:
                    yield BridgeStreamChunk(buffer, columns=columns)
                    buffer = []
            if buffer:
                yield BridgeStreamChunk(buffer, columns=columns)

        def _close() -> None:
            try:
                result.consume()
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
        validate_pagination_parameters(statement, parameters)
        self._reject_statement_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        engine = self._engine_name()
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
                    total_records += len(b.get("batch", []))
                    self._tx.run(statement, _adapt_bolt_parameters(b))
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    total_records += len(batch_item.parameters.get("batch", []))
                    self._tx.run(
                        batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
                    )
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
    """Asynchronous Neo4j / Memgraph Bolt protocol driver bridge."""

    def __init__(
        self,
        driver: Any,
        database: str | None = None,
        *,
        engine: str | None = None,
    ) -> None:
        """Initializes AsyncNeo4jBoltBridge.

        Args:
            driver: Async Neo4j driver instance.
            database: Optional target database name.
            engine: Optional Bolt engine name (``'neo4j'`` or ``'memgraph'``).
        """
        self.driver = driver
        self.database = database
        self.engine = _resolve_bolt_engine(engine)

    def _engine_name(self) -> str:
        """Returns `'memgraph'` for Memgraph Bolt bridges and `'neo4j'` otherwise."""
        return _resolve_bolt_engine(getattr(self, "engine", None), getattr(self, "dialect", None))

    def _bolt_option_policy(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> tuple[str | None, float | None, dict[str, Any] | None, tuple[str, ...] | None]:
        engine = self._engine_name()
        if engine == "memgraph":
            return apply_bridge_options(
                engine,
                supported=frozenset({"timeout", "tx_metadata"}),
                database=database,
                timeout=timeout,
                tx_metadata=tx_metadata,
                bookmarks=bookmarks,
                fixed_database="memgraph",
            )
        return apply_bridge_options(
            engine,
            supported=frozenset({"database", "timeout", "tx_metadata", "bookmarks"}),
            database=database,
            timeout=timeout,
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
        """Asynchronously executes Cypher statement over async Bolt session."""
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db:
            session_kwargs["database"] = effective_db
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None:
            session_kwargs["bookmarks"] = bms_config
        async with self.driver.session(**session_kwargs) as session:
            return await _bolt_execute_async(
                session.run,
                statement,
                parameters,
                tx_metadata=meta,
                timeout=to,
                engine=self._engine_name(),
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
        """Opens a pull-based server-side Bolt stream on an async driver session."""
        validate_pagination_parameters(statement, parameters)
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        fetch_size = max(1, int(fetch_size))
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db:
            session_kwargs["database"] = effective_db
        bms_config = _neo4j_bookmarks(bms)
        if bms_config is not None:
            session_kwargs["bookmarks"] = bms_config
        session = self.driver.session(fetch_size=fetch_size, **session_kwargs)
        query_arg = _build_neo4j_query(statement, tx_metadata=meta, timeout=to)
        engine = self._engine_name()
        try:
            result = await _await_if_needed(
                session.run(query_arg, _adapt_bolt_parameters(parameters or {}))
            )
            keys = await _await_if_needed(result.keys()) if hasattr(result, "keys") else ()
        except BaseException as exc:
            await _await_if_needed(session.close())
            if to is not None and _is_bolt_timeout_exception(exc):
                raise wrap_driver_error(
                    exc, code="TIMEOUT", engine=engine, backend="bridge"
                ) from exc
            raise

        columns = tuple(str(key) for key in keys)

        async def _chunks() -> Any:
            buffer: list[dict[str, Any]] = []
            try:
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
            except Exception as exc:
                if to is not None and _is_bolt_timeout_exception(exc):
                    raise wrap_driver_error(
                        exc, code="TIMEOUT", engine=engine, backend="bridge"
                    ) from exc
                raise

        return AsyncBridgeStream(
            _chunks(),
            columns=columns,
            is_server_streaming=True,
            close_callback=session.close,
        )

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
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0
        session_kwargs = {"database": self.database} if self.database else {}

        async with self.driver.session(**session_kwargs) as session:
            if isinstance(plan_or_statement, str):
                statement = plan_or_statement
                batch_list = batches or []
                total_batches = len(batch_list)
                for b in batch_list:
                    batch_data = b.get("batch", [])
                    total_records += len(batch_data)
                    await session.run(statement, _adapt_bolt_parameters(b))
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    batch_data = batch_item.parameters.get("batch", [])
                    total_records += len(batch_data)
                    await session.run(
                        batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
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

    async def begin_transaction(
        self,
        *,
        database: str | None = None,
        timeout: float | None = None,
        tx_metadata: Mapping[str, Any] | None = None,
        bookmarks: Sequence[str] | None = None,
    ) -> AsyncNeo4jBoltTransaction:
        """Begins an explicit async Bolt transaction and leases one driver session."""
        db, to, meta, bms = self._bolt_option_policy(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        effective_db = db if db is not None else self.database
        session_kwargs: dict[str, Any] = {}
        if effective_db:
            session_kwargs["database"] = effective_db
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
            engine=self._engine_name(),
            database=effective_db,
            timeout=to,
        )

    async def close(self) -> None:
        """Closes the underlying async driver."""
        if hasattr(self.driver, "close"):
            if inspect.iscoroutinefunction(self.driver.close):
                await self.driver.close()
            else:
                self.driver.close()


class AsyncNeo4jBoltTransaction:
    """Explicit async Bolt transaction holding one driver session."""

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
    ) -> None:
        """Initializes the transaction wrapper.

        Args:
            session: Async neo4j driver session.
            tx: Async neo4j transaction.
            engine: Optional Bolt engine name (``'neo4j'`` or ``'memgraph'``).
            database: Database the transaction was begun against.
            timeout: Timeout the transaction was begun with.
        """
        self._engine = _resolve_bolt_engine(engine)
        self._database = database
        self._timeout = timeout
        self._session = session
        self._tx = tx
        self._state = "ACTIVE"
        self._open_stream = False
        self._active_stream: Any = None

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
        validate_pagination_parameters(statement, parameters)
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

        async def _close() -> None:
            try:
                if hasattr(result, "consume"):
                    await _await_if_needed(result.consume())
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
        validate_pagination_parameters(statement, parameters)
        self._reject_statement_options(
            database=database,
            timeout=timeout,
            tx_metadata=tx_metadata,
            bookmarks=bookmarks,
        )
        engine = self._engine_name()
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
                    total_records += len(b.get("batch", []))
                    await self._tx.run(statement, _adapt_bolt_parameters(b))
            else:
                statement = plan_or_statement.statement
                for batch_item in plan_or_statement:
                    total_batches += 1
                    total_records += len(batch_item.parameters.get("batch", []))
                    await self._tx.run(
                        batch_item.statement, _adapt_bolt_parameters(batch_item.parameters)
                    )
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
        """Commits the transaction and closes the driver session."""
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
        """Rolls the transaction back and closes the driver session."""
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
