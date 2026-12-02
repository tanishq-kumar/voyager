"""FalkorDB sessions default to the ``falkordb`` dialect (bh-b7).

A FalkorDB bridge or URI records ``dialect = "falkordb"`` so queries compile
with the FalkorDB-aware Cypher emitter without the caller passing an explicit
``dialect=``. Explicit dialects always win, common Cypher queries and bulk
plans stay byte-identical to ``cypher``, and the FalkorDB DDL emitters are
selected for schema work.
"""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    Query,
    Session,
    create_bridge,
    fn,
)
from voyager_ogm.bridge import AsyncFalkorDBBridge, FalkorDBBridge
from voyager_ogm.ingestion import create_bulk_create_plan
from voyager_ogm.schema import SchemaManager
from voyager_ogm.session import _default_dialect_for_uri

PERSON_LABEL = "ZzBhB7Person"
KNOWS_TYPE = "ZZ_BH_B7_KNOWS"


class ZzBhB7Person(Node):
    __label__ = PERSON_LABEL
    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field(index=True)
    age: int


class _FakeGraph:
    """Minimal FalkorDB graph recording executed statements."""

    def __init__(self, name: str = "voyager_graph") -> None:
        self.name = name
        self.queries: list[tuple[str, Any]] = []

    def query(self, statement: str, parameters: Any = None) -> Any:
        self.queries.append((statement, parameters))
        return SimpleNamespace(header=[], result_set=[])


def _bridge(graph: _FakeGraph | None = None) -> FalkorDBBridge:
    target = graph if graph is not None else _FakeGraph()
    return FalkorDBBridge(target, graph_name=target.name)


def _mock_falkor_client(monkeypatch: pytest.MonkeyPatch) -> MagicMock:
    pytest.importorskip("falkordb")
    client = MagicMock()
    from falkordb import FalkorDB

    monkeypatch.setattr(FalkorDB, "from_url", MagicMock(return_value=client))
    return client


def _filter_query() -> Query:
    p = ZzBhB7Person.alias("p")
    return Query.match(p).where(p.age > 30).return_(a=p.name)


def _traversal_query() -> Query:
    p = ZzBhB7Person.alias("p")
    q = ZzBhB7Person.alias("q")
    return Query.match(p).to(KNOWS_TYPE).node(q).return_(a=p.name, b=q.name)


def _aggregate_query() -> Query:
    p = ZzBhB7Person.alias("p")
    return Query.match(p).return_(total=fn.count(p.id))


def _write_query() -> Query:
    p = ZzBhB7Person.alias("p")
    return Query.match(p).where(p.id == 1).set(p.name == "Ada").return_(a=p.name)


def _exists_query() -> Query:
    p1 = ZzBhB7Person.alias("p1")
    p2 = ZzBhB7Person.alias("p2")
    sub = Query.match(p1).to(KNOWS_TYPE).node(p2)
    return Query.match(p1).where(fn.exists(sub)).return_(a=p1.name)


# ---------------------------------------------------------------------------
# Bridge / URI / session dialect resolution
# ---------------------------------------------------------------------------


def test_falkordb_bridge_records_dialect() -> None:
    fake = _FakeGraph()
    assert FalkorDBBridge(fake).dialect == "falkordb"
    assert AsyncFalkorDBBridge(fake).dialect == "falkordb"


@pytest.mark.parametrize(
    "scheme", ["falkordb", "falkordbs", "falkor", "redis", "rediss", "valkey", "valkeys"]
)
def test_default_dialect_for_falkordb_uri_schemes(scheme: str) -> None:
    assert _default_dialect_for_uri(f"{scheme}://192.0.2.1:6379/graph") == "falkordb"


@pytest.mark.parametrize("scheme", ["falkordb", "redis"])
def test_create_bridge_falkordb_uris_record_dialect(
    scheme: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    _mock_falkor_client(monkeypatch)

    sync_bridge = create_bridge(f"{scheme}://192.0.2.1:6379/zz_bh_b7")
    assert isinstance(sync_bridge, FalkorDBBridge)
    assert sync_bridge.dialect == "falkordb"

    async_bridge = create_bridge(f"{scheme}://192.0.2.1:6379/zz_bh_b7", is_async=True)
    assert isinstance(async_bridge, AsyncFalkorDBBridge)
    assert async_bridge.dialect == "falkordb"


@pytest.mark.parametrize("scheme", ["falkordb", "redis"])
def test_session_uri_defaults_to_falkordb_dialect(
    scheme: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    _mock_falkor_client(monkeypatch)

    session = Session(f"{scheme}://192.0.2.1:6379/zz_bh_b7_graph", backend="bridge")
    assert session.dialect == "falkordb"
    assert session.graph_name == "zz_bh_b7_graph"

    async_session = AsyncSession(f"{scheme}://192.0.2.1:6379/zz_bh_b7_graph", backend="bridge")
    assert async_session.dialect == "falkordb"
    assert async_session.graph_name == "zz_bh_b7_graph"


def test_session_bridge_defaults_to_falkordb_dialect() -> None:
    session = Session(bridge=_bridge())
    assert session.dialect == "falkordb"

    async_session = AsyncSession(bridge=AsyncFalkorDBBridge(_FakeGraph()))
    assert async_session.dialect == "falkordb"


def test_explicit_dialect_wins_over_falkordb_uri_and_bridge(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _mock_falkor_client(monkeypatch)

    session = Session("falkordb://192.0.2.1:6379/zz_bh_b7", dialect="cypher", backend="bridge")
    assert session.dialect == "cypher"
    async_session = AsyncSession(
        "redis://192.0.2.1:6379/zz_bh_b7", dialect="cypher", backend="bridge"
    )
    assert async_session.dialect == "cypher"

    assert Session(bridge=_bridge(), dialect="cypher").dialect == "cypher"
    assert (
        AsyncSession(bridge=AsyncFalkorDBBridge(_FakeGraph()), dialect="cypher").dialect == "cypher"
    )


# ---------------------------------------------------------------------------
# Query / bulk / DDL behaviour
# ---------------------------------------------------------------------------


def test_default_falkordb_session_rejects_exists_subquery() -> None:
    fake = _FakeGraph()
    session = Session(bridge=_bridge(fake))
    assert session.dialect == "falkordb"

    with pytest.raises(ValueError, match="falkordb"):
        _exists_query().compile(session.dialect)

    with pytest.raises(ValueError, match="falkordb"):
        session.execute(_exists_query())
    assert fake.queries == []


@pytest.mark.parametrize(
    "query",
    [_filter_query, _traversal_query, _aggregate_query, _write_query],
    ids=["filter", "traversal", "aggregate", "write"],
)
def test_falkordb_query_matches_cypher_except_rejected_constructs(query: Any) -> None:
    compiled_cypher = query().compile("cypher")
    compiled_falkordb = query().compile("falkordb")
    assert compiled_falkordb.statement == compiled_cypher.statement
    assert compiled_falkordb.parameters == compiled_cypher.parameters


def test_falkordb_query_warns_about_path_modes_like_cypher() -> None:
    p = ZzBhB7Person.alias("p")
    query = Query.match(p).path_mode("TRAIL").return_(a=p.name)

    with pytest.warns(UserWarning, match="does not support explicit path search modes"):
        cypher = query.compile("cypher")
    with pytest.warns(UserWarning, match="does not support explicit path search modes"):
        falkordb = query.compile("falkordb")
    assert falkordb.statement == cypher.statement


def test_falkordb_bulk_plan_matches_cypher() -> None:
    data = [
        {"id": 1, "name": "Ada", "age": 36},
        {"id": 2, "name": "Grace", "age": 45},
    ]
    session = Session(bridge=_bridge())
    assert session.dialect == "falkordb"

    plan = session.bulk_create(ZzBhB7Person, data)
    cypher_plan = create_bulk_create_plan(ZzBhB7Person, data, dialect="cypher")
    assert plan.dialect == "falkordb"
    assert plan.statement == cypher_plan.statement
    assert plan.total_records == cypher_plan.total_records


def test_falkordb_session_uses_falkordb_index_ddl() -> None:
    fake = _FakeGraph()
    session = Session(bridge=_bridge(fake))

    statements = SchemaManager.generate_index_ddl(ZzBhB7Person, dialect=session.dialect)
    assert statements == SchemaManager.generate_index_ddl(ZzBhB7Person, dialect="falkordb")
    assert statements == ["CREATE INDEX FOR (n:ZzBhB7Person) ON (n.name)"]

    executed = session.create_indexes(ZzBhB7Person)
    assert executed == statements
    assert fake.queries[0][0] == statements[0]


def test_falkordb_session_full_schema_ddl_raises_the_existing_error() -> None:
    session = Session(bridge=_bridge())
    with pytest.raises(NotImplementedError, match="FALKORDB"):
        SchemaManager.generate_ddl(ZzBhB7Person, dialect=session.dialect)
