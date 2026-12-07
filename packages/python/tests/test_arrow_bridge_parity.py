"""Offline unit tests covering all #508 bridge Arrow/Polars/stream/URI parity cases.

Validates:
1. Transaction ``execute_to_arrow()`` across bridges (no UUID pointer bytes, direct
   bridge paths, empty OID-typed schema preservation).
2. ``BridgeStreamChunk.to_record_batch()`` and ``as_format="polars"`` on graph entities,
   ``Point``, ``Duration``, ``TIMETZ``, ``Json``, and ``UUID``.
3. Bridge ``ResultStream.to_arrow_reader()`` resolving null-only first batches before
   fixing the schema, preserving typed empty schemas, reconciling later null chunks, and
   rejecting incompatible drift.
4. Canonical Arrow field types, ``voyager.*`` metadata, and Polars dtypes matching the
   native Arrow builder.
5. FalkorDB / Redis / Valkey URI path -> ``graph_name`` parity on native vs bridge.
"""

from __future__ import annotations

import datetime
import json
import uuid
from decimal import Decimal
from typing import Any, NamedTuple
from unittest.mock import MagicMock
from zoneinfo import ZoneInfo

import pytest
import voyager_ogm
import voyager_ogm._voyager_rs
import voyager_ogm.session
from voyager_ogm import AsyncSession, Session
from voyager_ogm._arrow_builder import (
    pg_column_hints_from_description,
    records_to_arrow,
)
from voyager_ogm.bridge import (
    AsyncMockBridge,
    AsyncNeo4jBoltBridge,
    AsyncPostgresBridge,
    AsyncRelateBridge,
    DuckDbBridge,
    FalkorDBBridge,
    MockBridge,
    Neo4jBoltBridge,
    PostgresBridge,
    RelateBridge,
)
from voyager_ogm.bridges.base import (
    BridgeResult,
    BridgeStreamChunk,
    DatabaseBridge,
)
from voyager_ogm.entities import GraphNode, GraphPath, GraphRelationship
from voyager_ogm.types import Duration, Json, Point

pa: Any = pytest.importorskip("pyarrow")
pl: Any = pytest.importorskip("polars")


# ---------------------------------------------------------------------------
# Helpers & fakes
# ---------------------------------------------------------------------------


class _FakePgCol(NamedTuple):
    name: str
    type_code: int
    internal_size: int | None = None


def _pg_col(name: str, type_code: int, internal_size: int | None = None) -> _FakePgCol:
    return _FakePgCol(name=name, type_code=type_code, internal_size=internal_size)


class _FakePgCursor:
    def __init__(
        self,
        description: list[_FakePgCol],
        rows: list[tuple[Any, ...]],
    ) -> None:
        self.description = description
        self._rows = list(rows)
        self._idx = 0
        self.closed = False

    def execute(self, stmt: Any, params: Any = None) -> None:
        del stmt, params

    def fetchall(self) -> list[tuple[Any, ...]]:
        rem = self._rows[self._idx :]
        self._idx = len(self._rows)
        return rem

    def fetchmany(self, size: int) -> list[tuple[Any, ...]]:
        chunk = self._rows[self._idx : self._idx + size]
        self._idx += len(chunk)
        return chunk

    def close(self) -> None:
        self.closed = True

    def __enter__(self) -> _FakePgCursor:
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()


class _FakePgConn:
    def __init__(self, description: list[_FakePgCol], rows: list[tuple[Any, ...]]) -> None:
        self._description = description
        self._rows = rows
        self.autocommit = True

    def cursor(self, name: str | None = None) -> _FakePgCursor:
        del name
        return _FakePgCursor(self._description, self._rows)

    def commit(self) -> None:
        pass

    def rollback(self) -> None:
        pass


class _NullChunkBridge(DatabaseBridge):
    """Custom bridge emitting a ``pa.null()`` batch 1 followed by ``pa.int64()`` batch 2."""

    dialect = "cypher"

    def begin_transaction(self) -> Any:
        raise NotImplementedError

    def execute_bulk(self, plan_or_statement: Any, batches: Any = None) -> Any:
        raise NotImplementedError

    def execute_to_polars(self, statement: str, parameters: dict[str, Any] | None = None) -> Any:
        raise NotImplementedError

    def ping(self) -> bool:
        return True

    def close(self) -> None:
        pass

    def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 100,
    ) -> Any:
        del statement, parameters, fetch_size
        b1 = pa.RecordBatch.from_arrays([pa.array([None, None], type=pa.null())], names=["v"])
        b2 = pa.RecordBatch.from_arrays([pa.array([3, 4], type=pa.int64())], names=["v"])
        batches = [b1, b2]

        class _ReaderStream:
            columns = ("v",)
            is_server_streaming = True
            is_closed = False

            def next_batch(self) -> Any:
                if not batches:
                    return None
                return batches.pop(0)

            def close(self) -> None:
                self.is_closed = True

        return _ReaderStream()

    def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        del statement, parameters
        return []


# ---------------------------------------------------------------------------
# Case 1: Transaction.execute_to_arrow() on bridges
# ---------------------------------------------------------------------------


def test_bridge_tx_execute_to_arrow_pg_uuid_and_empty_schema() -> None:
    """PG bridge tx.execute_to_arrow emits Arrow UUID (never pointer bytes) and typed empty schemas."""
    uid = uuid.UUID("12345678-1234-5678-1234-567812345678")
    desc = [
        _pg_col("u", 2950),
        _pg_col("dec", 1700),
        _pg_col("tz", 1266),
        _pg_col("j", 3802),
        _pg_col("iv", 1186),
    ]
    conn_rows = _FakePgConn(
        desc,
        [
            (
                uid,
                Decimal("12.34"),
                datetime.time(10, 30, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=2))),
                {"a": 1},
                datetime.timedelta(days=2, seconds=5),
            )
        ],
    )
    bridge_rows = PostgresBridge(conn_rows, dialect="sql_pgq")
    with Session(bridge=bridge_rows, dialect="sql_pgq") as session:
        session_tbl = session.execute_to_arrow("SELECT ...")
        with session.transaction() as tx:
            tx_tbl = tx.execute_to_arrow("SELECT ...")

    assert session_tbl.schema.equals(tx_tbl.schema, check_metadata=True)
    assert tx_tbl.schema.field("u").type == pa.uuid()
    assert tx_tbl.schema.field("u").metadata == {b"voyager.type": b"uuid"}
    assert tx_tbl.to_pylist()[0]["u"] == uid
    assert tx_tbl.schema.field("dec").type == pa.decimal128(38, 2)
    assert tx_tbl.schema.field("tz").metadata == {b"voyager.type": b"time_tz"}
    assert tx_tbl.schema.field("j").metadata == {
        b"voyager.encoding": b"json",
        b"voyager.type": b"json",
    }

    conn_empty = _FakePgConn([_pg_col("u", 2950), _pg_col("n", 20), _pg_col("b", 16)], [])
    with Session(
        bridge=PostgresBridge(conn_empty, dialect="sql_pgq"), dialect="sql_pgq"
    ) as session:
        empty_session = session.execute_to_arrow("SELECT ...")
        with session.transaction() as tx:
            empty_tx = tx.execute_to_arrow("SELECT ...")

    assert empty_session.schema.equals(empty_tx.schema, check_metadata=True)
    assert empty_tx.schema.field("u").type == pa.uuid()
    assert empty_tx.schema.field("n").type == pa.int64()
    assert empty_tx.schema.field("b").type == pa.bool_()
    assert empty_tx.num_rows == 0


def test_transaction_fallback_avoids_polars_to_arrow_loss() -> None:
    """Transactions over bridges lacking execute_to_arrow use canonical records_to_arrow directly."""
    uid = uuid.uuid4()

    class _NoArrowBridgeTx:
        state = "ACTIVE"
        is_active = True
        supports_savepoints = False

        def execute(
            self, statement: str, parameters: dict[str, Any] | None = None
        ) -> list[dict[str, Any]]:
            del statement, parameters
            return [{"u": uid, "pt": Point(srid=4326, x=1.0, y=2.0), "j": Json({"k": 1})}]

        def execute_to_polars(self, *args: Any, **kwargs: Any) -> Any:
            raise AssertionError("execute_to_arrow fallback must not go through execute_to_polars")

        def commit(self) -> None:
            pass

        def rollback(self) -> None:
            pass

    class _NoArrowBridge(DatabaseBridge):
        dialect = "cypher"

        def execute(
            self, statement: str, parameters: dict[str, Any] | None = None
        ) -> list[dict[str, Any]]:
            del statement, parameters
            return []

        def begin_transaction(self) -> _NoArrowBridgeTx:
            return _NoArrowBridgeTx()

        def execute_bulk(self, plan_or_statement: Any, batches: Any = None) -> Any:
            raise NotImplementedError

        def execute_to_polars(
            self, statement: str, parameters: dict[str, Any] | None = None
        ) -> Any:
            raise NotImplementedError

        def ping(self) -> bool:
            return True

        def close(self) -> None:
            pass

    session = Session(bridge=_NoArrowBridge(), dialect="cypher")
    with session.transaction() as tx:
        tbl = tx.execute_to_arrow("RETURN 1")
    assert tbl.schema.field("u").type == pa.uuid()
    assert tbl.schema.field("pt").metadata == {b"voyager.type": b"point"}
    assert tbl.schema.field("j").metadata == {
        b"voyager.encoding": b"json",
        b"voyager.type": b"json",
    }
    session.close()


def test_mock_and_bridge_classes_expose_execute_to_arrow() -> None:
    """Sync and async bridge & transaction classes provide execute_to_arrow."""
    uid = uuid.uuid4()
    bridge = MockBridge()
    bridge.queue_result([{"u": uid}])
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.transaction() as tx:
            tbl = tx.execute_to_arrow("RETURN 1")
    assert tbl.schema.field("u").type == pa.uuid()
    assert tbl.to_pylist() == [{"u": uid}]

    for cls in (
        MockBridge,
        AsyncMockBridge,
        PostgresBridge,
        AsyncPostgresBridge,
        Neo4jBoltBridge,
        AsyncNeo4jBoltBridge,
        FalkorDBBridge,
        RelateBridge,
        AsyncRelateBridge,
    ):
        assert callable(getattr(cls, "execute_to_arrow", None))


@pytest.mark.asyncio
async def test_async_mock_tx_execute_to_arrow() -> None:
    """Async bridge transaction execute_to_arrow matches canonical Arrow schema."""
    uid = uuid.uuid4()
    bridge = AsyncMockBridge()
    bridge.sync_mock.queue_result([{"u": uid, "j": Json({"x": 1})}])
    async with AsyncSession(bridge=bridge, dialect="cypher") as session:
        async with session.transaction() as tx:
            tbl = await tx.execute_to_arrow("RETURN 1")
    assert tbl.schema.field("u").type == pa.uuid()
    assert tbl.schema.field("j").metadata == {
        b"voyager.encoding": b"json",
        b"voyager.type": b"json",
    }


# ---------------------------------------------------------------------------
# Case 2: BridgeStreamChunk.to_record_batch() & Polars streaming parity
# ---------------------------------------------------------------------------


def test_bridge_stream_chunk_to_record_batch_entities_point_duration_timetz() -> None:
    """BridgeStreamChunk.to_record_batch() matches records_to_arrow() on complex types."""
    node = GraphNode(id="n1", labels=frozenset({"Person"}), properties={"name": "Ada"})
    other = GraphNode(id="n2", labels=frozenset({"Person"}), properties={"name": "Bob"})
    rel = GraphRelationship(
        id="r1", type="KNOWS", start_id="n1", end_id="n2", properties={"since": 2024}
    )
    path = GraphPath(nodes=(node, other), relationships=(rel,))
    pt = Point(srid=4979, x=1.5, y=2.5, z=3.5)
    dur_sub = Duration(months=0, days=0, seconds=5, nanoseconds=250_000_000)
    dur_cal = Duration(months=1, days=2, seconds=3, nanoseconds=0)
    tz = datetime.time(
        12, 34, 56, tzinfo=datetime.timezone(datetime.timedelta(hours=5, minutes=30))
    )
    uid = uuid.uuid4()

    rows = [
        {
            "n": node,
            "r": rel,
            "p": path,
            "pt": pt,
            "dur_sub": dur_sub,
            "dur_cal": dur_cal,
            "tz": tz,
            "u": uid,
        }
    ]
    chunk = BridgeStreamChunk(rows, columns=("n", "r", "p", "pt", "dur_sub", "dur_cal", "tz", "u"))
    batch = chunk.to_record_batch()
    expected = records_to_arrow(rows, columns=chunk.columns)

    assert isinstance(batch, pa.RecordBatch)
    assert batch.schema.equals(expected.schema, check_metadata=True)
    assert pa.Table.from_batches([batch]).equals(expected)
    assert batch.schema.field("n").metadata[b"voyager.kind"] == b"node"
    assert batch.schema.field("r").metadata[b"voyager.kind"] == b"relationship"
    assert batch.schema.field("p").metadata[b"voyager.kind"] == b"path"
    assert batch.schema.field("pt").metadata == {b"voyager.type": b"point"}
    assert batch.schema.field("dur_sub").type == pa.duration("us")
    assert batch.schema.field("dur_cal").metadata == {b"voyager.type": b"duration"}
    assert batch.schema.field("tz").metadata == {b"voyager.type": b"time_tz"}
    assert batch.schema.field("u").type == pa.uuid()

    bridge = MockBridge()
    bridge.queue_result(rows)
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("MATCH (n) RETURN n", fetch_size=1, as_format="polars") as stream:
            frames = list(stream)
    assert len(frames) == 1
    assert isinstance(frames[0], pl.DataFrame)
    assert frames[0].schema["pt"] == pl.Struct(
        {"srid": pl.Int64, "x": pl.Float64, "y": pl.Float64, "z": pl.Float64}
    )
    assert frames[0].schema["dur_sub"] == pl.Duration("us")
    assert frames[0].schema["dur_cal"] == pl.Struct(
        {"months": pl.Int64, "days": pl.Int64, "seconds": pl.Int64, "nanoseconds": pl.Int64}
    )
    assert frames[0].schema["tz"] == pl.String
    assert frames[0].schema["u"] == pl.Binary


# ---------------------------------------------------------------------------
# Case 3: Bridge to_arrow_reader() null-only batch probe & reconciliation
# ---------------------------------------------------------------------------


def test_bridge_to_arrow_reader_resolves_null_only_first_batch_buffered() -> None:
    """Null-only batch 1 followed by int64 batch 2 resolves to int64 without drift error."""
    bridge = MockBridge()
    bridge.queue_result([{"v": None}, {"v": None}, {"v": 3}, {"v": 4}])
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("UNWIND [null, null, 3, 4] AS v RETURN v", fetch_size=2) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            table = reader.read_all()
    assert table.to_pydict() == {"v": [None, None, 3, 4]}


def test_bridge_to_arrow_reader_resolves_pa_null_first_batch() -> None:
    """A custom bridge or DuckDB-style pa.null() batch 1 followed by int64 batch 2 resolves to int64."""
    with Session(bridge=_NullChunkBridge(), dialect="cypher") as session:
        with session.stream("RETURN 1", fetch_size=2) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            table = reader.read_all()
    assert table.to_pydict() == {"v": [None, None, 3, 4]}


def test_bridge_to_arrow_reader_typed_then_null_reconciles_and_rejects_bad_drift() -> None:
    """Typed batch 1 followed by all-null batch 2 yields typed nulls; bad drift raises ValueError."""
    uid = uuid.uuid4()
    bridge = MockBridge()
    bridge.queue_result(
        [
            {"u": uid, "pt": Point(srid=4326, x=1.0, y=2.0)},
            {"u": uid, "pt": Point(srid=4326, x=3.0, y=4.0)},
            {"u": None, "pt": None},
        ]
    )
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("MATCH (n) RETURN n", fetch_size=2) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema.field("u").type == pa.uuid()
            assert reader.schema.field("pt").metadata == {b"voyager.type": b"point"}
            tbl = reader.read_all()
    assert tbl.to_pydict()["u"] == [uid, uid, None]
    assert tbl.to_pydict()["pt"][2] is None

    bridge_bad = MockBridge()
    bridge_bad.queue_result([{"v": 1}, {"v": "oops"}])
    with Session(bridge=bridge_bad, dialect="cypher") as session:
        with session.stream("RETURN 1", fetch_size=1) as stream:
            reader = stream.to_arrow_reader()
            with pytest.raises(ValueError, match="SchemaDriftError"):
                reader.read_all()
        assert session.active_stream_count == 0


def test_bridge_to_arrow_reader_rejects_value_changing_drift() -> None:
    """Arrow drift never coerces numeric strings to ints or ints to bools."""
    bridge = MockBridge()
    bridge.queue_result([{"v": i} for i in range(1, 8)] + [{"v": "8"}, {"v": "9"}])
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("UNWIND range(1, 9) AS v RETURN v", fetch_size=7) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            with pytest.raises(ValueError, match="SchemaDriftError on column 'v'"):
                reader.read_all()
        assert session.active_stream_count == 0

    bool_bridge = MockBridge()
    bool_bridge.queue_result([{"v": True}] * 7 + [{"v": 8}, {"v": 9}])
    with Session(bridge=bool_bridge, dialect="cypher") as session:
        with session.stream("UNWIND range(1, 9) AS v RETURN v", fetch_size=7) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.bool_(), nullable=True)])
            with pytest.raises(ValueError, match="SchemaDriftError on column 'v'"):
                reader.read_all()
        assert session.active_stream_count == 0


def test_bridge_to_arrow_reader_matches_native_widening_policy() -> None:
    """Only the native widenings are allowed: float64 lock accepts int64, not the reverse."""
    bridge = MockBridge()
    bridge.queue_result([{"v": 1.5}, {"v": 2.5}, {"v": 3}, {"v": 4}])
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("UNWIND range(1, 4) AS v RETURN v", fetch_size=2) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.float64(), nullable=True)])
            assert reader.read_all().to_pydict() == {"v": [1.5, 2.5, 3.0, 4.0]}

    int_bridge = MockBridge()
    int_bridge.queue_result([{"v": 1}, {"v": 2}, {"v": 3.5}, {"v": 4.5}])
    with Session(bridge=int_bridge, dialect="cypher") as session:
        with session.stream("UNWIND range(1, 4) AS v RETURN v", fetch_size=2) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            with pytest.raises(ValueError, match="SchemaDriftError on column 'v'"):
                reader.read_all()
        assert session.active_stream_count == 0


def test_bridge_to_arrow_reader_preserves_empty_pg_schema() -> None:
    """0-row PG bridge stream preserves OID-typed empty schema in to_arrow_reader()."""
    conn = _FakePgConn([_pg_col("u", 2950), _pg_col("v", 20)], [])
    with Session(bridge=PostgresBridge(conn, dialect="sql_pgq"), dialect="sql_pgq") as session:
        with session.stream("SELECT ...") as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema.field("u").type == pa.uuid()
            assert reader.schema.field("v").type == pa.int64()
            assert reader.read_all().num_rows == 0


def test_duckdb_null_only_first_batch_resolves_in_arrow_reader() -> None:
    """DuckDB bridge stream starting with an all-NULL chunk resolves from later int64 rows."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect()
    with Session(bridge=DuckDbBridge(con), dialect="duckpgq") as session:
        with session.stream(
            "SELECT CASE WHEN i <= 2 THEN NULL ELSE CAST(i AS BIGINT) END AS v "
            "FROM range(1, 5) AS t(i) ORDER BY i",
            fetch_size=2,
        ) as stream:
            reader = stream.to_arrow_reader()
            tbl = reader.read_all()
    assert tbl.schema.field("v").type == pa.int64()
    assert tbl.to_pydict() == {"v": [None, None, 3, 4]}


# ---------------------------------------------------------------------------
# Case 4: TIMETZ / Point / Json / null canonical Arrow + Polars metadata
# ---------------------------------------------------------------------------


def test_canonical_arrow_and_polars_metadata_parity() -> None:
    """TIMETZ, Point, Json, Decimal, UUID, and all-null match native Arrow metadata & Polars dtypes."""
    tz = datetime.time(8, 15, 30, 500_000, tzinfo=datetime.timezone(datetime.timedelta(hours=-4)))
    dtz = datetime.datetime(2026, 6, 1, 12, 0, tzinfo=ZoneInfo("Europe/Berlin"))
    pt = Point(srid=4326, x=1.0, y=2.0)
    rows = [
        {
            "u": uuid.uuid4(),
            "tz": tz,
            "dtz": dtz,
            "pt": pt,
            "j": Json({"nested": [1, True]}),
            "dec": Decimal("12.34"),
            "n": None,
        }
    ]
    bridge_res = BridgeResult(
        rows,
        columns=("u", "tz", "dtz", "pt", "j", "dec", "n"),
        column_hints=pg_column_hints_from_description(
            [
                _pg_col("u", 2950),
                _pg_col("tz", 1266),
                _pg_col("dtz", 1184),
                _pg_col("j", 3802),
                _pg_col("dec", 1700),
            ],
        ),
    )
    bridge = MockBridge()
    bridge.queue_result(bridge_res)
    with Session(bridge=bridge, dialect="cypher") as session:
        res = session.execute("RETURN 1")
        # Calling to_polars() before to_arrow() must not strip Arrow metadata.
        df = res.to_polars()
        tbl = res.to_arrow()

    assert tbl.schema.field("u").type == pa.uuid()
    assert tbl.schema.field("u").metadata == {b"voyager.type": b"uuid"}
    assert tbl.schema.field("tz").type == pa.string()
    assert tbl.schema.field("tz").metadata == {b"voyager.type": b"time_tz"}
    assert tbl.schema.field("dtz").type == pa.timestamp("us", tz="Europe/Berlin")
    assert tbl.schema.field("pt").metadata == {b"voyager.type": b"point"}
    assert [f.nullable for f in tbl.schema.field("pt").type] == [False, False, False, True]
    assert tbl.schema.field("j").metadata == {
        b"voyager.encoding": b"json",
        b"voyager.type": b"json",
    }
    assert json.loads(tbl.to_pydict()["j"][0]) == {"nested": [1, True]}
    assert tbl.schema.field("dec").type == pa.decimal128(38, 2)
    assert tbl.schema.field("n").type == pa.string()

    assert df.schema["u"] == pl.Binary
    assert df.schema["tz"] == pl.String
    assert df.schema["j"] == pl.String
    assert df.schema["n"] == pl.String
    assert df.schema["dec"] == pl.Decimal(38, 2)


# ---------------------------------------------------------------------------
# Case 5: FalkorDB URI path -> graph_name parity
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("uri", "expected"),
    [
        ("falkordb://192.0.2.1:6379/zz_fix508_g1", "zz_fix508_g1"),
        ("falkordbs://192.0.2.1:6379/zz_fix508_g1", "zz_fix508_g1"),
        ("falkor://192.0.2.1:6379/zz_fix508_g1", "zz_fix508_g1"),
        ("redis://192.0.2.1:6379/zz_fix508_g2", "zz_fix508_g2"),
        ("rediss://192.0.2.1:6379/zz_fix508_g2", "zz_fix508_g2"),
        ("valkey://192.0.2.1:6379/zz_fix508_g3", "zz_fix508_g3"),
        ("valkeys://192.0.2.1:6379/zz_fix508_g3", "zz_fix508_g3"),
        ("falkordb://192.0.2.1:6379/ignored?graph=zz_fix508_q", "zz_fix508_q"),
        ("redis://192.0.2.1:6379?graph_name=zz_fix508_qn", "zz_fix508_qn"),
        ("falkordb://192.0.2.1:6379", "voyager_graph"),
        ("redis://192.0.2.1:6379/", "voyager_graph"),
    ],
)
def test_falkordb_uri_graph_name_parity_native_vs_bridge(
    uri: str, expected: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Native and bridge Sessions resolve the exact same graph_name from FalkorDB/Redis URIs."""
    pytest.importorskip("falkordb")
    from falkordb import FalkorDB

    fake_client = MagicMock()
    monkeypatch.setattr(FalkorDB, "from_url", MagicMock(return_value=fake_client))
    monkeypatch.setattr(voyager_ogm._voyager_rs, "NativeClient", MagicMock())

    native_session = Session(uri, backend="native")
    bridge_session = Session(uri, backend="bridge")
    async_native = AsyncSession(uri, backend="native")
    async_bridge = AsyncSession(uri, backend="bridge")
    try:
        assert native_session.graph_name == expected
        assert bridge_session.graph_name == expected
        assert async_native.graph_name == expected
        assert async_bridge.graph_name == expected
    finally:
        native_session.close()
        bridge_session.close()
