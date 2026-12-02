"""Bridge vs native parity tests for values, Arrow/Polars exports, and streams (#508).

Compares ``backend="native"`` and ``backend="bridge"`` (and validates DuckDB bridge
parity across execute / execute_to_arrow / execute_to_polars / stream, both session
and transaction) for UUID, date/time/datetime (with and without zones), TIMETZ,
duration, point, JSON, null-only columns, and node/relationship/path.
"""

from __future__ import annotations

import datetime
import json
import math
import uuid
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import Session
from voyager_ogm.entities import GraphNode, GraphPath, GraphRelationship
from voyager_ogm.types import Point

pa: Any = pytest.importorskip("pyarrow")
pl: Any = pytest.importorskip("polars")

HOST = get_test_host()
PG19_PORT = 5456
AGE_PORT = 5455
NEO4J_PORT = 7687
FALKORDB_PORT = 6379


def _norm(val: Any) -> Any:
    """Normalizes graph entities and floating/JSON values for cross-backend comparison."""
    if isinstance(val, GraphNode):
        return ("node", sorted(val.labels), {k: _norm(v) for k, v in val.properties.items()})
    if isinstance(val, GraphRelationship):
        return ("rel", val.type, {k: _norm(v) for k, v in val.properties.items()})
    if isinstance(val, GraphPath):
        return (
            "path",
            [_norm(n) for n in val.nodes],
            [_norm(r) for r in val.relationships],
        )
    if isinstance(val, Point):
        return (val.srid, val.x, val.y, val.z)
    if isinstance(val, list):
        return [_norm(item) for item in val]
    if isinstance(val, dict):
        return {k: _norm(v) for k, v in val.items()}
    return val


def _assert_arrow_table_parity(
    native_tbl: pa.Table,
    bridge_tbl: pa.Table,
    *,
    json_columns: set[str] | None = None,
    graph_columns: set[str] | None = None,
) -> None:
    """Asserts Arrow schemas (types + metadata) and column values match between native and bridge."""
    assert bridge_tbl.schema.equals(native_tbl.schema, check_metadata=True), (
        f"Schema mismatch:\nbridge={bridge_tbl.schema}\nnative={native_tbl.schema}"
    )
    assert bridge_tbl.num_rows == native_tbl.num_rows
    json_cols = json_columns or set()
    graph_cols = graph_columns or set()
    n_dict = native_tbl.to_pydict()
    b_dict = bridge_tbl.to_pydict()
    for col in native_tbl.column_names:
        v_type = (native_tbl.schema.field(col).metadata or {}).get(b"voyager.type")
        for nv, bv in zip(n_dict[col], b_dict[col], strict=True):
            if col in graph_cols:
                np = json.loads(nv)
                bp = json.loads(bv)
                for key in ("labels", "type", "properties", "nodes", "relationships"):
                    if key in np or key in bp:
                        # Skip runtime id/elementId differences across separate inserts; check structure.
                        if key in ("labels", "type", "properties"):
                            assert bp.get(key) == np.get(key)
                        elif key == "nodes":
                            assert [
                                (x.get("labels"), x.get("properties")) for x in bp.get(key, [])
                            ] == [(x.get("labels"), x.get("properties")) for x in np.get(key, [])]
                        elif key == "relationships":
                            assert [
                                (x.get("type"), x.get("properties")) for x in bp.get(key, [])
                            ] == [(x.get("type"), x.get("properties")) for x in np.get(key, [])]
            elif col in json_cols:
                assert (json.loads(bv) if bv is not None else None) == (
                    json.loads(nv) if nv is not None else None
                )
            elif v_type == b"time_tz" and isinstance(nv, str) and isinstance(bv, str):
                assert datetime.time.fromisoformat(bv) == datetime.time.fromisoformat(nv)
            elif v_type == b"datetime_tz" and isinstance(nv, str) and isinstance(bv, str):
                assert datetime.datetime.fromisoformat(bv) == datetime.datetime.fromisoformat(nv)
            elif isinstance(nv, float) and isinstance(bv, float) and math.isnan(nv):
                assert math.isnan(bv)
            else:
                assert bv == nv


def _assert_polars_parity(native_df: pl.DataFrame, bridge_df: pl.DataFrame) -> None:
    """Asserts Polars column names and dtypes match between native and bridge."""
    assert bridge_df.schema == native_df.schema, (
        f"Polars schema mismatch:\nbridge={bridge_df.schema}\nnative={native_df.schema}"
    )
    assert bridge_df.height == native_df.height


def _skip_if_port_closed(name: str, port: int) -> None:
    if not is_port_open(HOST, port):
        pytest.skip(f"{name} not reachable on {HOST}:{port}")


# ---------------------------------------------------------------------------
# PostgreSQL 19 (bridge + native, session + transaction)
# ---------------------------------------------------------------------------


@pytest.mark.live
def test_parity_pg19_native_vs_bridge_session_tx_and_stream() -> None:
    """PG19 native and bridge match on execute, execute_to_arrow, execute_to_polars, and stream."""
    _skip_if_port_closed("PG19", PG19_PORT)
    pytest.importorskip("psycopg")

    uri = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"
    query = (
        "SELECT "
        "'12345678-1234-5678-1234-567812345678'::uuid AS u, "
        "'2026-06-15'::date AS d, "
        "'10:20:30'::time AS t, "
        "'10:20:30+02:00'::timetz AS tz, "
        "'2026-06-15T10:20:30'::timestamp AS dt, "
        "'2026-06-15T10:20:30+02:00'::timestamptz AS dtz, "
        "INTERVAL '1 year 2 days 5 seconds' AS iv, "
        '\'{"k": [1, true], "s": "hi"}\'::jsonb AS j, '
        "12.34::numeric(10, 2) AS dec, "
        "NULL::text AS n_txt, "
        "NULL AS n_dyn"
    )
    empty_query = "SELECT NULL::uuid AS u, 1::bigint AS id, '01:02:03+00'::timetz AS tz WHERE false"
    null_then_int_query = (
        "SELECT v FROM (VALUES (NULL, 1), (NULL, 2), (3, 3), (4, 4)) AS t(v, ord) ORDER BY ord"
    )

    s_native = Session(uri, dialect="sql_pgq", backend="native")
    s_bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        # Session execute / arrow / polars
        n_exec = s_native.execute(query).all()
        b_exec = s_bridge.execute(query).all()
        assert [_norm(r) for r in b_exec] == [_norm(r) for r in n_exec]

        n_arr = s_native.execute_to_arrow(query)
        b_arr = s_bridge.execute_to_arrow(query)
        _assert_arrow_table_parity(n_arr, b_arr, json_columns={"j"})
        _assert_arrow_table_parity(
            s_native.execute(query).to_arrow(),
            s_bridge.execute(query).to_arrow(),
            json_columns={"j"},
        )

        n_pl = s_native.execute_to_polars(query)
        b_pl = s_bridge.execute_to_polars(query)
        _assert_polars_parity(n_pl, b_pl)

        # Transaction execute_to_arrow / execute_to_polars / empty schema
        with s_native.transaction() as tx_n, s_bridge.transaction() as tx_b:
            _assert_arrow_table_parity(
                tx_n.execute_to_arrow(query),
                tx_b.execute_to_arrow(query),
                json_columns={"j"},
            )
            _assert_polars_parity(
                tx_n.execute_to_polars(query),
                tx_b.execute_to_polars(query),
            )
            assert tx_b.execute_to_arrow(empty_query).schema.equals(
                tx_n.execute_to_arrow(empty_query).schema, check_metadata=True
            )

        # Streaming: as_format="arrow", as_format="polars", to_arrow_reader() null-first
        with (
            s_native.stream(query, fetch_size=1, as_format="arrow") as st_n,
            s_bridge.stream(query, fetch_size=1, as_format="arrow") as st_b,
        ):
            t_n = pa.Table.from_batches(list(st_n))
            t_b = pa.Table.from_batches(list(st_b))
            _assert_arrow_table_parity(t_n, t_b, json_columns={"j"})

        with (
            s_native.stream(query, fetch_size=1, as_format="polars") as st_n,
            s_bridge.stream(query, fetch_size=1, as_format="polars") as st_b,
        ):
            _assert_polars_parity(next(iter(st_n)), next(iter(st_b)))

        with (
            s_native.stream(null_then_int_query, fetch_size=2) as st_n,
            s_bridge.stream(null_then_int_query, fetch_size=2) as st_b,
        ):
            r_n = st_n.to_arrow_reader()
            r_b = st_b.to_arrow_reader()
            assert r_b.schema == r_n.schema
            assert r_b.read_all().to_pydict() == r_n.read_all().to_pydict()
    finally:
        s_native.close()
        s_bridge.close()


# ---------------------------------------------------------------------------
# Apache AGE (bridge + native, session + transaction)
# ---------------------------------------------------------------------------


@pytest.mark.live
def test_parity_age_native_vs_bridge_session_tx_and_stream() -> None:
    """Apache AGE native and bridge match on scalars, mixed lists/maps, node/rel/path, and streams."""
    _skip_if_port_closed("Apache AGE", AGE_PORT)
    pytest.importorskip("psycopg")

    graph_name = f"zz_fix508_age_{uuid.uuid4().hex[:8]}"
    uri = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph?graph={graph_name}"
    s_native = Session(uri, backend="native")
    s_bridge = Session(uri, backend="bridge")
    try:
        s_bridge.execute(f"SELECT create_graph('{graph_name}')")
        query = (
            f"SELECT * FROM cypher('{graph_name}', $$ "
            "CREATE p=(a:ZzPerson {name: 'Ada', tags: ['x', 1], meta: {k: true}})"
            "-[r:ZZ_KNOWS {weight: 1.5}]->(b:ZzPerson {name: 'Bob'}) "
            "RETURN a, r, p, a.tags AS tags, a.meta AS meta, null AS n "
            "$$) AS (a agtype, r agtype, p agtype, tags agtype, meta agtype, n agtype)"
        )

        n_rows = s_native.execute(query).all()
        b_rows = s_bridge.execute(query).all()
        assert [_norm(r) for r in b_rows] == [_norm(r) for r in n_rows]

        graph_cols = {"a", "r", "p"}
        json_cols = {"tags", "meta"}
        _assert_arrow_table_parity(
            s_native.execute_to_arrow(query),
            s_bridge.execute_to_arrow(query),
            json_columns=json_cols,
            graph_columns=graph_cols,
        )
        _assert_polars_parity(
            s_native.execute_to_polars(query),
            s_bridge.execute_to_polars(query),
        )

        with s_native.transaction() as tx_n, s_bridge.transaction() as tx_b:
            _assert_arrow_table_parity(
                tx_n.execute_to_arrow(query),
                tx_b.execute_to_arrow(query),
                json_columns=json_cols,
                graph_columns=graph_cols,
            )
            _assert_polars_parity(
                tx_n.execute_to_polars(query),
                tx_b.execute_to_polars(query),
            )

        with (
            s_native.stream(query, fetch_size=1, as_format="arrow") as st_n,
            s_bridge.stream(query, fetch_size=1, as_format="arrow") as st_b,
        ):
            _assert_arrow_table_parity(
                pa.Table.from_batches(list(st_n)),
                pa.Table.from_batches(list(st_b)),
                json_columns=json_cols,
                graph_columns=graph_cols,
            )
    finally:
        try:
            s_bridge.execute(f"SELECT drop_graph('{graph_name}', true)")
        except Exception:
            pass
        s_native.close()
        s_bridge.close()


# ---------------------------------------------------------------------------
# Neo4j (bridge + native, session + transaction)
# ---------------------------------------------------------------------------


@pytest.mark.live
def test_parity_neo4j_native_vs_bridge_session_tx_and_stream() -> None:
    """Neo4j native and bridge match across temporal, point, duration, null, and entity types."""
    _skip_if_port_closed("Neo4j", NEO4J_PORT)
    pytest.importorskip("neo4j")

    uri = f"neo4j://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"
    scalar_q = (
        "RETURN "
        "date('2026-06-15') AS d, "
        "localtime('10:20:30') AS lt, "
        "time('10:20:30+02:00') AS tz, "
        "localdatetime('2026-06-15T10:20:30') AS ldt, "
        "datetime('2026-06-15T10:20:30[Europe/Berlin]') AS dtz, "
        "duration({months: 1, days: 2, seconds: 5}) AS dur, "
        "point({latitude: 37.7, longitude: -122.4}) AS pt2, "
        "point({latitude: 37.7, longitude: -122.4, height: 10.5}) AS pt3, "
        "null AS n"
    )
    graph_q = (
        "CREATE p=(a:ZzFix508Node {name: 'Ada'})-[r:ZZ_FIX508_REL {w: 1}]->"
        "(b:ZzFix508Node {name: 'Bob'}) "
        "RETURN a, r, p, point({x: 1.0, y: 2.0}) AS pt, duration('P1DT2S') AS dur"
    )
    null_then_int_q = "UNWIND [null, null, 3, 4] AS v RETURN v"

    s_native = Session(uri, dialect="cypher", backend="native")
    s_bridge = Session(uri, dialect="cypher", backend="bridge")
    try:
        # Clean up any leftover label nodes before/after
        s_bridge.execute("MATCH (n:ZzFix508Node) DETACH DELETE n")

        assert [_norm(r) for r in s_bridge.execute(scalar_q).all()] == [
            _norm(r) for r in s_native.execute(scalar_q).all()
        ]
        _assert_arrow_table_parity(
            s_native.execute_to_arrow(scalar_q),
            s_bridge.execute_to_arrow(scalar_q),
        )
        _assert_polars_parity(
            s_native.execute_to_polars(scalar_q),
            s_bridge.execute_to_polars(scalar_q),
        )

        # Graph node/relationship/path inside transactions (rolled back to avoid side effects)
        with s_native.transaction() as tx_n, s_bridge.transaction() as tx_b:
            _assert_arrow_table_parity(
                tx_n.execute_to_arrow(graph_q),
                tx_b.execute_to_arrow(graph_q),
                graph_columns={"a", "r", "p"},
            )
            _assert_polars_parity(
                tx_n.execute_to_polars(graph_q),
                tx_b.execute_to_polars(graph_q),
            )
            with (
                tx_n.stream(graph_q, fetch_size=1, as_format="arrow") as st_n,
                tx_b.stream(graph_q, fetch_size=1, as_format="arrow") as st_b,
            ):
                _assert_arrow_table_parity(
                    pa.Table.from_batches(list(st_n)),
                    pa.Table.from_batches(list(st_b)),
                    graph_columns={"a", "r", "p"},
                )
            with (
                tx_n.stream(graph_q, fetch_size=1, as_format="polars") as st_n,
                tx_b.stream(graph_q, fetch_size=1, as_format="polars") as st_b,
            ):
                _assert_polars_parity(next(iter(st_n)), next(iter(st_b)))
            tx_n.rollback()
            tx_b.rollback()

        # Bridge to_arrow_reader resolves null-only first batch to int64
        with s_bridge.stream(null_then_int_q, fetch_size=2) as st_b:
            reader = st_b.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            assert reader.read_all().to_pydict() == {"v": [None, None, 3, 4]}
    finally:
        try:
            s_bridge.execute("MATCH (n:ZzFix508Node) DETACH DELETE n")
        except Exception:
            pass
        s_native.close()
        s_bridge.close()


# ---------------------------------------------------------------------------
# FalkorDB (bridge + native, URI path -> graph_name, values & stream)
# ---------------------------------------------------------------------------


@pytest.mark.live
def test_parity_falkordb_native_vs_bridge_uri_values_and_stream() -> None:
    """FalkorDB native and bridge share graph_name from URI path and produce identical Arrow/Polars."""
    _skip_if_port_closed("FalkorDB", FALKORDB_PORT)
    falkordb_mod: Any = pytest.importorskip("falkordb")

    graph_name = f"zz_fix508_falkor_{uuid.uuid4().hex[:8]}"
    uri = f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}"
    q_scalars = (
        "RETURN "
        "point({latitude: 37.7, longitude: -122.4}) AS pt, "
        "date('2026-06-15') AS d, "
        "localtime('10:20:30') AS lt, "
        "localdatetime('2026-06-15T10:20:30') AS ldt, "
        "duration({days: 2, seconds: 5}) AS dur, "
        "null AS n"
    )
    q_graph = (
        "CREATE p=(a:ZzPerson {name: 'Ada'})-[r:ZZ_KNOWS {since: 2024}]->"
        "(b:ZzPerson {name: 'Bob'}) RETURN a, r, p"
    )

    s_native = Session(uri, backend="native")
    s_bridge = Session(uri, backend="bridge")
    try:
        assert s_native.graph_name == graph_name
        assert s_bridge.graph_name == graph_name

        assert [_norm(r) for r in s_bridge.execute(q_scalars).all()] == [
            _norm(r) for r in s_native.execute(q_scalars).all()
        ]
        _assert_arrow_table_parity(
            s_native.execute_to_arrow(q_scalars),
            s_bridge.execute_to_arrow(q_scalars),
        )
        _assert_polars_parity(
            s_native.execute_to_polars(q_scalars),
            s_bridge.execute_to_polars(q_scalars),
        )

        with (
            s_native.stream(q_scalars, fetch_size=1, as_format="arrow") as st_n,
            s_bridge.stream(q_scalars, fetch_size=1, as_format="arrow") as st_b,
        ):
            _assert_arrow_table_parity(
                pa.Table.from_batches(list(st_n)),
                pa.Table.from_batches(list(st_b)),
            )

        _assert_arrow_table_parity(
            s_native.execute_to_arrow(q_graph),
            s_bridge.execute_to_arrow(q_graph),
            graph_columns={"a", "r", "p"},
        )
    finally:
        s_native.close()
        s_bridge.close()
        try:
            falkordb_mod.FalkorDB(host=HOST, port=FALKORDB_PORT).select_graph(graph_name).delete()
        except Exception:
            pass


# ---------------------------------------------------------------------------
# DuckDB (offline bridge parity across execute / to_arrow / to_polars / stream)
# ---------------------------------------------------------------------------


def test_parity_duckdb_bridge_session_tx_and_stream() -> None:
    """DuckDB session, tx, and stream produce consistent Arrow/Polars schemas and resolve null-first."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect()

    query = (
        "SELECT "
        "CAST('12345678-1234-5678-1234-567812345678' AS UUID) AS u, "
        "DATE '2026-06-15' AS d, "
        "TIME '10:20:30' AS t, "
        "TIMETZ '10:20:30+02:00' AS tz, "
        "TIMESTAMP '2026-06-15 10:20:30' AS dt, "
        "INTERVAL '1 day 5 seconds' AS iv, "
        "CAST('{\"k\": [1, true]}' AS JSON) AS j, "
        "CAST(12.34 AS DECIMAL(10, 2)) AS dec, "
        "NULL AS n"
    )
    with Session(bridge=con, dialect="duckpgq") as session:
        tbl_session = session.execute_to_arrow(query)
        pl_session = session.execute_to_polars(query)
        with session.transaction() as tx:
            tbl_tx = tx.execute_to_arrow(query)
            pl_tx = tx.execute_to_polars(query)
            with tx.stream(query, fetch_size=1, as_format="arrow") as st_arr:
                tbl_stream = pa.Table.from_batches(list(st_arr))
            with tx.stream(query, fetch_size=1, as_format="polars") as st_pl:
                pl_stream = next(iter(st_pl))

        assert tbl_tx.schema.equals(tbl_session.schema, check_metadata=True)
        assert tbl_stream.schema.equals(tbl_session.schema, check_metadata=True)
        assert pl_tx.schema == pl_session.schema
        assert pl_stream.schema == pl_session.schema
        assert tbl_session.schema.field("tz").metadata == {b"voyager.type": b"time_tz"}
        assert tbl_session.schema.field("j").metadata == {
            b"voyager.encoding": b"json",
            b"voyager.type": b"json",
        }

        with session.stream(
            "SELECT CASE WHEN i <= 2 THEN NULL ELSE CAST(i AS BIGINT) END AS v "
            "FROM range(1, 5) AS t(i) ORDER BY i",
            fetch_size=2,
        ) as stream:
            reader = stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            assert reader.read_all().to_pydict() == {"v": [None, None, 3, 4]}
