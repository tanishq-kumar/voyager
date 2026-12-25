"""Live Apache AGE checks that non-finite floats stay typed in entity properties."""

from __future__ import annotations

import json
import math
import os
import socket
import uuid
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import Field, Mapped, Node, Query, Relationship, Session

pytestmark = pytest.mark.live

HOST = get_test_host()
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
URI = f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"

psycopg: Any = None
try:
    import psycopg
except ImportError:
    pass


class ZzNativeNonfiniteNode(Node):
    __label__ = "ZzNativeNonfiniteNode"
    id: Mapped[str] = Field(primary_key=True)
    a: Mapped[float] = Field()
    b: Mapped[float] = Field()
    c: Mapped[float] = Field()


class ZzNativeNonfiniteRel(Relationship, type_name="ZZ_NATIVE_NONFINITE_REL"):
    x: Mapped[float] = Field()


def _require_age() -> None:
    message = f"Apache AGE is not reachable on {HOST}:{AGE_PORT}"
    try:
        with socket.create_connection((HOST, AGE_PORT), timeout=1.0):
            return
    except OSError:
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)


def _setup_graph(conn: Any, graph: str) -> None:
    with conn.cursor() as cur:
        cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
        cur.execute(f"SELECT ag_catalog.create_graph('{graph}')")


def _drop_graph(conn: Any, graph: str) -> None:
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
            cur.execute(f"SELECT ag_catalog.drop_graph('{graph}', true)")
    except Exception:
        pass


def _assert_nonfinite(value: Any, expected: float) -> None:
    if math.isnan(expected):
        assert isinstance(value, float) and math.isnan(value), value
    elif math.isinf(expected):
        assert isinstance(value, float) and value == expected, value


def test_live_native_age_nonfinite_entity_and_path_properties() -> None:
    _require_age()
    if psycopg is None:
        pytest.skip("psycopg is not installed")
    conn = psycopg.connect(
        host=HOST,
        port=AGE_PORT,
        user="postgres",
        password="voyagerpass123",
        dbname="voyager_graph",
        autocommit=True,
    )
    graph = f"zz_age_nonfinite_{uuid.uuid4().hex[:8]}"
    session = None
    try:
        _setup_graph(conn, graph)
        session = Session(
            URI,
            dialect="age",
            graph_name=graph,
            backend="native",
            pool_size=1,
        )
        first = ZzNativeNonfiniteNode(id="n1", a=float("nan"), b=float("inf"), c=float("-inf"))
        second = ZzNativeNonfiniteNode(id="n2", a=1.0, b=2.0, c=3.0)
        session.execute(Query.create(first, variable="n1"))
        session.execute(Query.create(second, variable="n2"))
        a = ZzNativeNonfiniteNode.alias("a")
        b = ZzNativeNonfiniteNode.alias("b")
        r = ZzNativeNonfiniteRel.alias("r")
        rel = ZzNativeNonfiniteRel(x=float("nan"))
        session.execute(
            Query.match(a)
            .where(a.id == "n1")
            .match(b)
            .where(b.id == "n2")
            .create_relationship(a, rel, b)
        )

        node_query = Query.match(a).where(a.id == "n1").return_(node=a)
        node = session.execute(node_query).first()["node"]
        _assert_nonfinite(node.properties["a"], float("nan"))
        _assert_nonfinite(node.properties["b"], float("inf"))
        _assert_nonfinite(node.properties["c"], float("-inf"))

        compiled_node = node_query.compile("age", graph_name=graph)
        arrow_raw = session.execute_to_arrow(compiled_node).column("node")[0].as_py()
        arrow_props = json.loads(arrow_raw)["properties"]
        _assert_nonfinite(arrow_props["a"], float("nan"))
        _assert_nonfinite(arrow_props["b"], float("inf"))
        _assert_nonfinite(arrow_props["c"], float("-inf"))

        polars_raw = session.execute_to_polars(compiled_node)["node"][0]
        polars_props = json.loads(polars_raw)["properties"]
        _assert_nonfinite(polars_props["a"], float("nan"))
        _assert_nonfinite(polars_props["b"], float("inf"))
        _assert_nonfinite(polars_props["c"], float("-inf"))

        path = session.execute(
            Query.match()
            .path_variable("p")
            .node(a)
            .to(r)
            .node(b)
            .where(a.id == "n1")
            .where(b.id == "n2")
            .return_(p="p")
        ).first()["p"]
        _assert_nonfinite(path.nodes[0].properties["a"], float("nan"))
        _assert_nonfinite(path.nodes[0].properties["b"], float("inf"))
        _assert_nonfinite(path.nodes[0].properties["c"], float("-inf"))
        _assert_nonfinite(path.relationships[0].properties["x"], float("nan"))
    finally:
        if session is not None:
            session.close()
        _drop_graph(conn, graph)
        conn.close()
