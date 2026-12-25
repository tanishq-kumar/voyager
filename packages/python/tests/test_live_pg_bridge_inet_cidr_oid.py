"""PostgreSQL bridge decodes inet, cidr arrays and oid as text like native."""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import Field, Mapped, Node, Query, Session

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"
PORTS = [("pg19", 5456), ("age", 5455)]

QUERY = (
    "SELECT '192.168.1.1'::inet AS inet_host, "
    "'192.168.1.1/32'::inet AS inet_mask, "
    "'192.168.1.1/24'::inet AS inet_prefix, "
    "'192.168.1.0/24'::cidr AS network, "
    "ARRAY['192.168.1.1'::inet, '192.168.1.1/24'::inet] AS inet_list, "
    "ARRAY['192.168.1.0/24'::cidr] AS cidr_list, "
    "26::oid AS type_oid, "
    "ARRAY[26, 27]::oid[] AS oid_list, "
    "NULL::inet AS null_inet, "
    "NULL::cidr AS null_cidr, "
    "NULL::inet[] AS null_inet_list"
)


def _require_port(port: int, name: str) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return
    except OSError:
        message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_bridge_inet_cidr_and_oid_match_native_columns(name: str, port: int) -> None:
    _require_port(port, name)
    pytest.importorskip("psycopg")
    pa = pytest.importorskip("pyarrow")
    pytest.importorskip("polars")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    native = Session(uri, dialect="sql_pgq", backend="native")
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        assert bridge.execute(QUERY).all() == native.execute(QUERY).all()

        native_arrow = native.execute_to_arrow(QUERY)
        bridge_arrow = bridge.execute_to_arrow(QUERY)
        assert bridge_arrow.schema.equals(native_arrow.schema, check_metadata=True)
        assert bridge_arrow.to_pydict() == native_arrow.to_pydict()

        native_df = native.execute_to_polars(QUERY)
        bridge_df = bridge.execute_to_polars(QUERY)
        assert bridge_df.schema == native_df.schema
        assert bridge_df.to_dicts() == native_df.to_dicts()

        with bridge.stream(QUERY, fetch_size=1, as_format="arrow") as stream:
            assert pa.Table.from_batches(list(stream)).to_pydict() == native_arrow.to_pydict()
    finally:
        native.close()
        bridge.close()


NULL_QUERY = (
    "SELECT "
    "ARRAY[NULL::inet, '192.168.1.1'::inet] AS inet_list, "
    "ARRAY[NULL::cidr, '192.168.1.0/24'::cidr] AS cidr_list, "
    "ARRAY[NULL::oid, 26::oid] AS oid_list, "
    "ARRAY[ARRAY[NULL::inet, '192.168.1.1'::inet], "
    "ARRAY['10.0.0.1'::inet, NULL::inet]] AS inet_nested, "
    "ARRAY[ARRAY[NULL::cidr, '192.168.1.0/24'::cidr]] AS cidr_nested, "
    "ARRAY[ARRAY[NULL::oid, 26::oid]] AS oid_nested"
)


@pytest.mark.parametrize(("name", "port"), PORTS)
def test_bridge_preserves_sql_null_array_elements_like_native(name: str, port: int) -> None:
    _require_port(port, name)
    pytest.importorskip("psycopg")
    pa = pytest.importorskip("pyarrow")
    pytest.importorskip("polars")
    uri = f"postgresql://postgres:{PW}@{HOST}:{port}/voyager_graph"
    native = Session(uri, dialect="sql_pgq", backend="native")
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        assert bridge.execute(NULL_QUERY).all() == native.execute(NULL_QUERY).all()
        result = bridge.execute(NULL_QUERY).all()[0]
        assert result["inet_list"] == [None, "192.168.1.1"]
        assert result["cidr_list"] == [None, "192.168.1.0/24"]
        assert result["oid_list"] == [None, "26"]
        assert result["inet_nested"] == [[None, "192.168.1.1"], ["10.0.0.1", None]]
        assert result["cidr_nested"] == [[None, "192.168.1.0/24"]]
        assert result["oid_nested"] == [[None, "26"]]

        native_arrow = native.execute_to_arrow(NULL_QUERY)
        bridge_arrow = bridge.execute_to_arrow(NULL_QUERY)
        assert bridge_arrow.schema.equals(native_arrow.schema, check_metadata=True)
        assert bridge_arrow.to_pydict() == native_arrow.to_pydict()

        native_df = native.execute_to_polars(NULL_QUERY)
        bridge_df = bridge.execute_to_polars(NULL_QUERY)
        assert bridge_df.schema == native_df.schema
        assert bridge_df.to_dicts() == native_df.to_dicts()

        with bridge.stream(NULL_QUERY, fetch_size=1, as_format="arrow") as stream:
            assert pa.Table.from_batches(list(stream)).to_pydict() == native_arrow.to_pydict()
    finally:
        native.close()
        bridge.close()


def test_compiled_query_inet_cidr_and_oid_match_native_columns() -> None:
    """A Voyager-compiled SQL/PGQ query over inet/cidr/oid columns decodes like native."""
    _require_port(5456, "pg19")
    psycopg = pytest.importorskip("psycopg")
    pa = pytest.importorskip("pyarrow")
    pytest.importorskip("polars")

    table = f"zz_pg_net_{uuid.uuid4().hex[:8]}"
    graph = f"zz_pg_netg_{uuid.uuid4().hex[:8]}"
    label = "ZzPgNetCompiled"

    class NetNode(Node):
        __label__ = label
        id: Mapped[int] = Field(primary_key=True)
        inet_host: Mapped[str] = Field()
        network: Mapped[str] = Field()
        type_oid: Mapped[int] = Field()
        inet_list: Mapped[str] = Field()
        cidr_list: Mapped[str] = Field()
        oid_list: Mapped[str] = Field()

    raw = psycopg.connect(
        host=HOST,
        port=5456,
        user="postgres",
        password=PW,
        dbname="voyager_graph",
        connect_timeout=5,
        autocommit=True,
    )
    uri = f"postgresql://postgres:{PW}@{HOST}:5456/voyager_graph"
    native = Session(uri, dialect="sql_pgq", backend="native", pool_size=1)
    bridge = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        with raw.cursor() as cur:
            cur.execute(
                f'CREATE TABLE "{table}" (id INTEGER PRIMARY KEY, inet_host inet, '
                "network cidr, type_oid oid, inet_list inet[], cidr_list cidr[], "
                "oid_list oid[])"
            )
            cur.execute(
                f'INSERT INTO "{table}" VALUES '
                "(1, '192.168.1.1', '192.168.1.0/24', 26, "
                "ARRAY['192.168.1.1'::inet, NULL], ARRAY['192.168.1.0/24'::cidr], "
                "ARRAY[26::oid, 27::oid])"
            )
            cur.execute(
                f'CREATE PROPERTY GRAPH "{graph}" VERTEX TABLES ("{table}" LABEL "{label}")'
            )

        node = NetNode.alias("n")
        compiled = (
            Query.match(node)
            .return_(
                node.id,
                node.inet_host,
                node.network,
                node.type_oid,
                node.inet_list,
                node.cidr_list,
                node.oid_list,
            )
            .compile("sql_pgq", graph_name=graph)
        )

        assert bridge.execute(compiled).all() == native.execute(compiled).all()
        native_arrow = native.execute_to_arrow(compiled)
        bridge_arrow = bridge.execute_to_arrow(compiled)
        assert bridge_arrow.schema.equals(native_arrow.schema, check_metadata=True)
        assert bridge_arrow.to_pydict() == native_arrow.to_pydict()

        native_df = native.execute_to_polars(compiled)
        bridge_df = bridge.execute_to_polars(compiled)
        assert bridge_df.schema == native_df.schema
        assert bridge_df.to_dicts() == native_df.to_dicts()

        with bridge.stream(compiled, fetch_size=1, as_format="arrow") as stream:
            assert pa.Table.from_batches(list(stream)).to_pydict() == native_arrow.to_pydict()
    finally:
        native.close()
        bridge.close()
        try:
            with raw.cursor() as cur:
                cur.execute(f'DROP PROPERTY GRAPH IF EXISTS "{graph}" CASCADE')
                cur.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE')
        finally:
            raw.close()
