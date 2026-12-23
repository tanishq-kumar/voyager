"""Live tests for element-keyed identity map, label-set binding, and relationship identity."""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AmbiguousModelError,
    AsyncSession,
    Field,
    GraphNode,
    GraphRelationship,
    Mapped,
    Node,
    Query,
    Relationship,
    Session,
    VoyagerError,
    create_bridge,
    node,
    relationship,
)
from voyager_ogm.bridges import (
    AsyncNeo4jBoltBridge,
    Neo4jBoltBridge,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = "voyagerpass123"
NEO4J_526_PORT = 7687
NEO4J_2026_PORT = 7691
MEMGRAPH_PORT = 7688
FALKORDB_REDIS_PORT = 6379
FALKORDB_BOLT_PORT = 7689
AGE_PORT = 5455
PG19_PORT = 5456

PREFIX = "zz_impl294b_"
PERSON_LABEL = f"{PREFIX}Person"
EMP_LABEL = f"{PREFIX}Employee"
CONTRACTOR_LABEL = f"{PREFIX}Contractor"
REQ_SUB_LABEL = f"{PREFIX}RequiredSub"
NOKEY_LABEL = f"{PREFIX}NoKey"
KNOWS_TYPE = f"{PREFIX}KNOWS"
PGQ_EDGE_TYPE = f"{PREFIX}EDGE"


@node(labels=[PERSON_LABEL])
class Zz294bPerson(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)


@node(labels=[PERSON_LABEL, EMP_LABEL])
class Zz294bEmployee(Zz294bPerson):
    role: Mapped[str | None] = Field(default=None)


@node(labels=[PERSON_LABEL, CONTRACTOR_LABEL])
class Zz294bContractor(Zz294bPerson):
    agency: Mapped[str | None] = Field(default=None)


@node(labels=[PERSON_LABEL, REQ_SUB_LABEL])
class Zz294bRequiredSub(Zz294bPerson):
    dept: Mapped[str] = Field()


@node(labels=[NOKEY_LABEL])
class Zz294bNoKey(Node):
    note: Mapped[str] = Field()


@relationship(type_name=KNOWS_TYPE)
class Zz294bKnows(Relationship):
    since: Mapped[int] = Field(default=2020)


@relationship(type_name=PGQ_EDGE_TYPE)
class Zz294bPgqEdge(Relationship):
    edge_id: Mapped[str] = Field(primary_key=True)
    weight: Mapped[int] = Field(default=1)


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _skip_or_fail(port: int, name: str) -> None:
    if _reachable(port):
        return
    message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _assert_graph_multilabel_and_rel_identity(
    session: Session,
    *,
    tag: str,
    disabled_session: Session,
    falkor_id_reuse_check: bool = False,
) -> None:
    # Seed via Voyager OGM flush (multi-label employee + required subclass + base person)
    alice = Zz294bPerson(id=f"{tag}_a1", name="Alice", age=30)
    bob = Zz294bEmployee(id=f"{tag}_b1", name="Bob", age=35, role="Lead")
    carol = Zz294bRequiredSub(id=f"{tag}_c1", name="Carol", age=29, dept="Engineering")
    session.register(alice)
    session.register(bob)
    session.register(carol)
    session.flush()

    # Add extra unmapped label, tie node, and parallel edges via fluent/raw setup
    session.execute(
        f"MATCH (b:{PERSON_LABEL} {{id: $bid}}) SET b:ZzImpl294bVerified",
        {"bid": f"{tag}_b1"},
    )
    session.execute(
        f"CREATE (t:{PERSON_LABEL}:{EMP_LABEL}:{CONTRACTOR_LABEL} "
        "{id: $tid, name: 'Tie', age: 40})",
        {"tid": f"{tag}_t1"},
    )
    session.execute(
        f"CREATE (n:{NOKEY_LABEL} {{note: $note}})",
        {"note": f"{tag}_nk1"},
    )
    session.execute(
        f"MATCH (a:{PERSON_LABEL} {{id: $aid}}), (b:{PERSON_LABEL} {{id: $bid}}) "
        f"CREATE (a)-[:{KNOWS_TYPE} {{since: 2020}}]->(b), "
        f"(a)-[:{KNOWS_TYPE} {{since: 2024}}]->(b)",
        {"aid": f"{tag}_a1", "bid": f"{tag}_b1"},
    )

    # Fresh session to verify cold query hydration via ModelBinding + identity map
    session.clear()

    people = (
        session.query(Zz294bPerson)
        .where(Zz294bPerson.id.in_([f"{tag}_a1", f"{tag}_b1", f"{tag}_c1"]))
        .order_by(Zz294bPerson.id)
        .all()
    )
    assert len(people) == 3
    assert type(people[0]) is Zz294bPerson
    assert type(people[1]) is Zz294bEmployee
    assert type(people[2]) is Zz294bRequiredSub
    assert people[1].role == "Lead"
    assert people[2].dept == "Engineering"
    assert people[0].labels == frozenset({PERSON_LABEL})
    assert people[1].labels == frozenset({PERSON_LABEL, EMP_LABEL, "ZzImpl294bVerified"})
    assert people[1].class_labels == (PERSON_LABEL, EMP_LABEL)
    assert people[1].storage_label == PERSON_LABEL

    # Same object returned when queried through Employee / RequiredSub subclasses and session.get()
    people[1].name = "Bob Edited"
    emp_again = session.query(Zz294bEmployee).where(Zz294bEmployee.id == f"{tag}_b1").first()
    assert emp_again is people[1]
    assert emp_again.name == "Bob Edited"
    assert emp_again.role == "Lead"
    assert emp_again.dirty_fields == {"name": "Bob Edited"}
    req_again = session.query(Zz294bRequiredSub).where(Zz294bRequiredSub.id == f"{tag}_c1").first()
    assert req_again is people[2]
    assert req_again.dept == "Engineering"
    assert session.get(Zz294bPerson, f"{tag}_b1") is people[1]
    assert session.get(Zz294bEmployee, f"{tag}_b1") is people[1]
    assert session.get(Zz294bContractor, f"{tag}_b1") is None

    # execute() / to_polars() / to_arrow() never leak internal metadata columns
    raw_exec = session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_a1").execute()
    assert raw_exec.columns == ("id", "name", "age")
    assert "__voyager_eid" not in raw_exec.all()[0]
    assert "__voyager_labels" not in raw_exec.all()[0]
    df = session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_a1").to_polars()
    assert df.columns == ["id", "name", "age"]
    tbl = session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_a1").to_arrow()
    assert tbl.column_names == ["id", "name", "age"]

    # model=Base forces Base on multi-label node
    forced_base = (
        disabled_session.query(Zz294bPerson, model=Zz294bPerson)
        .where(Zz294bPerson.id == f"{tag}_b1")
        .first()
    )
    assert type(forced_base) is Zz294bPerson

    # Tie raises AmbiguousModelError; model= override resolves it
    with pytest.raises(AmbiguousModelError):
        session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_t1").all()
    tie_emp = (
        session.query(Zz294bPerson, model=Zz294bEmployee)
        .where(Zz294bPerson.id == f"{tag}_t1")
        .first()
    )
    assert type(tie_emp) is Zz294bEmployee

    # Parallel edges stay distinct in _rel_identity_map
    r_var = Zz294bKnows.alias("r")
    a_var = Zz294bPerson.alias("a")
    b_var = Zz294bPerson.alias("b")
    edge_rows = session.execute(
        Query.match(a_var)
        .to(r_var)
        .node(b_var)
        .where(a_var.id == f"{tag}_a1", b_var.id == f"{tag}_b1")
        .return_(r=r_var)
    ).all()
    assert len(edge_rows) == 2
    rel_objs = [session.hydrate(row["r"], model=Zz294bKnows) for row in edge_rows]
    assert all(isinstance(r, Zz294bKnows) for r in rel_objs)
    assert rel_objs[0] is not rel_objs[1]
    assert rel_objs[0] != rel_objs[1]
    assert {r.since for r in rel_objs} == {2020, 2024}
    # Re-hydrating same GraphRelationship returns the exact same Relationship object
    assert session.hydrate(edge_rows[0]["r"], model=Zz294bKnows) is rel_objs[0]

    # Unmapped GraphNode returned untouched
    unmapped = GraphNode(
        id=999,
        element_id="4:unmapped:999",
        labels=frozenset({f"{PREFIX}Unmapped"}),
        properties={"k": 1},
    )
    assert session.hydrate(unmapped) is unmapped

    # Disabled identity map returns distinct instances and keeps flush empty
    d1 = disabled_session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_a1").first()
    d2 = disabled_session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_a1").first()
    assert d1 is not None and d2 is not None
    assert d1 is not d2
    assert disabled_session.get(Zz294bPerson, f"{tag}_a1") is None
    d1.name = "Ignored"
    assert disabled_session.flush() == []

    if falkor_id_reuse_check:
        # PK-less node uses raw id; delete + evict + recreate returns fresh node
        nk1 = session.query(Zz294bNoKey).where(Zz294bNoKey.note == f"{tag}_nk1").first()
        assert isinstance(nk1, Zz294bNoKey)
        nk1_raw_id = nk1._raw_id
        assert nk1_raw_id is not None
        session.evict(nk1)
        session.execute(
            f"MATCH (n:{NOKEY_LABEL} {{note: $note}}) DELETE n",
            {"note": f"{tag}_nk1"},
        )
        session.execute(
            f"CREATE (n:{NOKEY_LABEL} {{note: $note}})",
            {"note": f"{tag}_nk2"},
        )
        nk2 = session.query(Zz294bNoKey).where(Zz294bNoKey.note == f"{tag}_nk2").first()
        assert isinstance(nk2, Zz294bNoKey)
        assert nk2.note == f"{tag}_nk2"
        assert nk2 is not nk1

        # Without evict(): raw-id reuse by a different label triggers stale-hit eviction
        nk2_raw_id = nk2._raw_id
        session.execute(
            f"MATCH (n:{NOKEY_LABEL} {{note: $note}}) DELETE n",
            {"note": f"{tag}_nk2"},
        )
        session.execute(
            f"CREATE (n:{PERSON_LABEL} {{id: $pid, name: 'Reused', age: 22}})",
            {"pid": f"{tag}_reused"},
        )
        # Simulate raw-id hit check via hydrate with the reused raw id on a different label
        reused_gnode = GraphNode(
            id=nk2_raw_id,
            labels=frozenset({PERSON_LABEL}),
            properties={"id": f"{tag}_reused", "name": "Reused", "age": 22},
        )
        reused_person = session.hydrate(reused_gnode)
        assert type(reused_person) is Zz294bPerson
        assert reused_person is not nk2


def _cleanup_cypher_tag(session: Session, tag: str) -> None:
    for lbl in (PERSON_LABEL, NOKEY_LABEL):
        session.execute(
            f"MATCH (n:{lbl}) WHERE n.id STARTS WITH $tag OR n.note STARTS WITH $tag "
            "DETACH DELETE n",
            {"tag": tag},
        )


def test_live_neo4j_526_identity_and_binding() -> None:
    _skip_or_fail(NEO4J_526_PORT, "Neo4j 5.26")
    uri = f"bolt://neo4j:{PW}@{HOST}:{NEO4J_526_PORT}"
    tag = f"{PREFIX}n526_{uuid.uuid4().hex[:8]}"
    session = Session(uri, dialect="cypher", pool_size=1)
    disabled = Session(uri, dialect="cypher", enable_identity_map=False, pool_size=1)
    try:
        assert session.identity_map_enabled is True
        _assert_graph_multilabel_and_rel_identity(session, tag=tag, disabled_session=disabled)
    finally:
        try:
            _cleanup_cypher_tag(session, tag)
        finally:
            disabled.close()
            session.close()


def test_live_neo4j_526_tx_stream_hides_metadata() -> None:
    _skip_or_fail(NEO4J_526_PORT, "Neo4j 5.26")
    uri = f"bolt://neo4j:{PW}@{HOST}:{NEO4J_526_PORT}"
    tag = f"{PREFIX}txs_{uuid.uuid4().hex[:8]}"
    session = Session(uri, dialect="cypher", pool_size=1)
    try:
        alice = Zz294bEmployee(id=f"{tag}_e1", name="Alice", age=31, role="Staff")
        session.register(alice)
        session.flush()

        model_q = session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_e1").query
        with session.transaction() as tx:
            stream = tx.stream(model_q)
            try:
                assert "__voyager_eid" not in stream.columns
                assert "__voyager_labels" not in stream.columns
                assert "id" in stream.columns
                assert "name" in stream.columns
                rows = list(stream.iter_rows())
                assert len(rows) == 1
                assert rows[0]["id"] == f"{tag}_e1"
                assert rows[0]["name"] == "Alice"
                assert "__voyager_eid" not in rows[0]
                assert "__voyager_labels" not in rows[0]
            finally:
                stream.close()
    finally:
        try:
            _cleanup_cypher_tag(session, tag)
        finally:
            session.close()


@pytest.mark.asyncio
async def test_live_neo4j_526_async_tx_stream_hides_metadata() -> None:
    _skip_or_fail(NEO4J_526_PORT, "Neo4j 5.26")
    uri = f"bolt://neo4j:{PW}@{HOST}:{NEO4J_526_PORT}"
    tag = f"{PREFIX}atxs_{uuid.uuid4().hex[:8]}"
    session = AsyncSession(uri, dialect="cypher", pool_size=1)
    try:
        alice = Zz294bEmployee(id=f"{tag}_e1", name="Alice", age=31, role="Staff")
        session.register(alice)
        await session.flush()

        model_q = session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_e1").query
        async with session.transaction() as atx:
            stream = atx.stream(model_q)
            await stream.open()
            try:
                assert "__voyager_eid" not in stream.columns
                assert "__voyager_labels" not in stream.columns
                assert "id" in stream.columns
                assert "name" in stream.columns
                rows = [row async for row in stream.iter_rows()]
                assert len(rows) == 1
                assert rows[0]["id"] == f"{tag}_e1"
                assert rows[0]["name"] == "Alice"
                assert "__voyager_eid" not in rows[0]
                assert "__voyager_labels" not in rows[0]
            finally:
                await stream.aclose()
    finally:
        try:
            for lbl in (PERSON_LABEL, NOKEY_LABEL):
                await session.execute(
                    f"MATCH (n:{lbl}) WHERE n.id STARTS WITH $tag OR n.note STARTS WITH $tag "
                    "DETACH DELETE n",
                    {"tag": tag},
                )
        finally:
            await session.close()


def test_live_neo4j_2026_identity_and_binding() -> None:
    _skip_or_fail(NEO4J_2026_PORT, "Neo4j 2026.04")
    uri = f"bolt://neo4j:{PW}@{HOST}:{NEO4J_2026_PORT}"
    tag = f"{PREFIX}n26_{uuid.uuid4().hex[:8]}"
    session = Session(uri, dialect="cypher_25", pool_size=1)
    disabled = Session(uri, dialect="cypher_25", enable_identity_map=False, pool_size=1)
    try:
        _assert_graph_multilabel_and_rel_identity(session, tag=tag, disabled_session=disabled)
    finally:
        try:
            _cleanup_cypher_tag(session, tag)
        finally:
            disabled.close()
            session.close()


def test_live_memgraph_identity_and_binding() -> None:
    _skip_or_fail(MEMGRAPH_PORT, "Memgraph")
    uri = f"bolt://{HOST}:{MEMGRAPH_PORT}"
    tag = f"{PREFIX}mg_{uuid.uuid4().hex[:8]}"
    session = Session(uri, dialect="cypher", pool_size=1)
    disabled = Session(uri, dialect="cypher", enable_identity_map=False, pool_size=1)
    try:
        _assert_graph_multilabel_and_rel_identity(session, tag=tag, disabled_session=disabled)
    finally:
        try:
            _cleanup_cypher_tag(session, tag)
        finally:
            disabled.close()
            session.close()


def test_live_falkordb_redis_identity_and_binding() -> None:
    _skip_or_fail(FALKORDB_REDIS_PORT, "FalkorDB Redis")
    redis = pytest.importorskip("redis")
    graph = f"{PREFIX}fbr_{uuid.uuid4().hex[:8]}"
    uri = f"falkordb://{HOST}:{FALKORDB_REDIS_PORT}/{graph}"
    client = redis.Redis(host=HOST, port=FALKORDB_REDIS_PORT, decode_responses=True)
    session = Session(uri, dialect="falkordb", pool_size=1)
    disabled = Session(uri, dialect="falkordb", enable_identity_map=False, pool_size=1)
    try:
        _assert_graph_multilabel_and_rel_identity(
            session,
            tag="fb",
            disabled_session=disabled,
            falkor_id_reuse_check=True,
        )
    finally:
        disabled.close()
        session.close()
        client.delete(graph)
        client.close()


def test_live_falkordb_bolt_identity_and_binding() -> None:
    _skip_or_fail(FALKORDB_BOLT_PORT, "FalkorDB Bolt")
    uri = f"bolt://{HOST}:{FALKORDB_BOLT_PORT}"
    tag = f"{PREFIX}fbb_{uuid.uuid4().hex[:8]}"
    session = Session(uri, dialect="falkordb", pool_size=1)
    disabled = Session(uri, dialect="falkordb", enable_identity_map=False, pool_size=1)
    try:
        _assert_graph_multilabel_and_rel_identity(
            session,
            tag=tag,
            disabled_session=disabled,
            falkor_id_reuse_check=True,
        )
    finally:
        try:
            _cleanup_cypher_tag(session, tag)
        finally:
            disabled.close()
            session.close()


@pytest.mark.asyncio
async def test_live_falkordb_bolt_bridge_probes_product_with_cypher_dialect() -> None:
    _skip_or_fail(FALKORDB_BOLT_PORT, "FalkorDB Bolt")
    neo4j = pytest.importorskip("neo4j")
    uri = f"bolt://{HOST}:{FALKORDB_BOLT_PORT}"
    tag = f"{PREFIX}fbbb_{uuid.uuid4().hex[:8]}"
    sync_drv = neo4j.GraphDatabase.driver(uri)
    sync_session = Session(bridge=Neo4jBoltBridge(sync_drv), dialect="cypher")
    uri_cypher = Session(uri, dialect="cypher", pool_size=1)
    async_drv = neo4j.AsyncGraphDatabase.driver(uri)
    async_session = AsyncSession(bridge=AsyncNeo4jBoltBridge(async_drv), dialect="cypher")
    try:
        emp = Zz294bEmployee(id=f"{tag}_e1", name="FalkorBolt", age=32, role="Lead")
        sync_session.register(emp)
        sync_session.flush()
        sync_session.clear()

        # Sync Neo4jBoltBridge with dialect="cypher" probes FalkorDB and uses id()
        loaded = sync_session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_e1").first()
        assert type(loaded) is Zz294bEmployee
        assert loaded.role == "Lead"

        # URI Session("bolt://...:7689", dialect="cypher") probes FalkorDB and uses id()
        loaded_uri = uri_cypher.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_e1").first()
        assert type(loaded_uri) is Zz294bEmployee
        assert loaded_uri.role == "Lead"

        # AsyncNeo4jBoltBridge with dialect="cypher" probes FalkorDB and uses id()
        loaded_async = (
            await async_session.query(Zz294bPerson).where(Zz294bPerson.id == f"{tag}_e1").first()
        )
        assert type(loaded_async) is Zz294bEmployee
        assert loaded_async.role == "Lead"
    finally:
        try:
            _cleanup_cypher_tag(sync_session, tag)
        finally:
            await async_session.close()
            await async_drv.close()
            uri_cypher.close()
            sync_session.close()
            sync_drv.close()


def test_live_relate_embedded_identity_and_binding() -> None:
    relate = pytest.importorskip("relate")
    conn = relate.connect(":memory:")
    session = Session(bridge=conn, dialect="cypher")
    disabled = Session(bridge=conn, dialect="cypher", enable_identity_map=False)
    try:
        _assert_graph_multilabel_and_rel_identity(session, tag="rl", disabled_session=disabled)
    finally:
        disabled.close()
        session.close()


def test_live_age_identity_and_binding() -> None:
    _skip_or_fail(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    graph = f"{PREFIX}age_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{AGE_PORT}/voyager_graph"
    raw = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        session = Session(bridge=create_bridge(uri), dialect="age", graph_name=graph)
        disabled = Session(
            bridge=create_bridge(uri),
            dialect="age",
            graph_name=graph,
            enable_identity_map=False,
        )
        try:
            # Multi-label writes must raise UNSUPPORTED_FEATURE on AGE
            with pytest.raises(VoyagerError) as ml_exc:
                session.bulk_create(Zz294bEmployee, [{"id": "e1", "name": "Bob", "age": 30}])
            assert ml_exc.value.code == "UNSUPPORTED_FEATURE"

            # Single-label node & parallel edges via AGE
            alice = Zz294bPerson(id="a1", name="Alice", age=30)
            bob = Zz294bPerson(id="b1", name="Bob", age=35)
            session.register(alice)
            session.register(bob)
            session.flush()
            with raw.cursor() as cur:
                cur.execute(
                    f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                    f"MATCH (a:{PERSON_LABEL} {{id: 'a1'}}), (b:{PERSON_LABEL} {{id: 'b1'}}) "
                    f"CREATE (a)-[:{KNOWS_TYPE} {{since: 2020}}]->(b), "
                    f"(a)-[:{KNOWS_TYPE} {{since: 2024}}]->(b) $$) AS (res agtype);"
                )
            session.clear()

            rows = session.query(Zz294bPerson).order_by(Zz294bPerson.id).all()
            assert [r.id for r in rows] == ["a1", "b1"]
            assert rows[0]._raw_id is not None
            assert rows[0].labels == frozenset({PERSON_LABEL})
            rows[0].name = "Alice Edited"
            assert session.query(Zz294bPerson).where(Zz294bPerson.id == "a1").first() is rows[0]
            assert session.get(Zz294bPerson, "a1") is rows[0]

            age_exec = session.query(Zz294bPerson).order_by(Zz294bPerson.id).execute()
            assert age_exec.columns == ("id", "name", "age")
            assert "__voyager_eid" not in age_exec.all()[0]
            assert session.query(Zz294bPerson).to_polars().columns == ["id", "name", "age"]

            r_var = Zz294bKnows.alias("r")
            a_var = Zz294bPerson.alias("a")
            b_var = Zz294bPerson.alias("b")
            edge_rows = session.execute(
                Query.match(a_var)
                .to(r_var)
                .node(b_var)
                .where(a_var.id == "a1", b_var.id == "b1")
                .return_(r=r_var)
            ).all()
            assert len(edge_rows) == 2
            rels = [session.hydrate(row["r"], model=Zz294bKnows) for row in edge_rows]
            assert rels[0] is not rels[1]
            assert rels[0] != rels[1]
            assert session.hydrate(edge_rows[0]["r"], model=Zz294bKnows) is rels[0]

            d1 = disabled.query(Zz294bPerson).where(Zz294bPerson.id == "a1").first()
            d2 = disabled.query(Zz294bPerson).where(Zz294bPerson.id == "a1").first()
            assert d1 is not None and d2 is not None and d1 is not d2
        finally:
            disabled.close()
            session.close()
    finally:
        with raw.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        raw.close()


def _assert_pgq_identity_contract(session: Session, disabled: Session) -> None:
    rows = session.query(Zz294bPerson).order_by(Zz294bPerson.id).all()
    assert [r.id for r in rows] == ["a1", "b1"]
    assert rows[0].element_id is None
    assert rows[0]._raw_id is None
    assert rows[0].labels == frozenset({PERSON_LABEL})
    rows[0].name = "Alice Edited"
    assert session.query(Zz294bPerson).where(Zz294bPerson.id == "a1").first() is rows[0]
    assert session.get(Zz294bPerson, "a1") is rows[0]

    # Relationship with primary_key=True tracks in _rel_identity_map
    pk_edge = session.hydrate(
        GraphRelationship(type=PGQ_EDGE_TYPE, properties={"edge_id": "e1", "weight": 5}),
        model=Zz294bPgqEdge,
    )
    assert isinstance(pk_edge, Zz294bPgqEdge)
    pk_edge_dup = session.hydrate(
        GraphRelationship(type=PGQ_EDGE_TYPE, properties={"edge_id": "e1", "weight": 5}),
        model=Zz294bPgqEdge,
    )
    assert pk_edge is pk_edge_dup

    # Relationship without primary_key=True raises NO_ELEMENT_IDENTITY when mutated/registered
    untracked = session.hydrate(
        GraphRelationship(type=KNOWS_TYPE, properties={"since": 2020}),
        model=Zz294bKnows,
    )
    assert isinstance(untracked, Zz294bKnows)
    with pytest.raises(VoyagerError) as mut_exc:
        untracked.since = 2021
    assert mut_exc.value.code == "NO_ELEMENT_IDENTITY"

    d1 = disabled.query(Zz294bPerson).where(Zz294bPerson.id == "a1").first()
    d2 = disabled.query(Zz294bPerson).where(Zz294bPerson.id == "a1").first()
    assert d1 is not None and d2 is not None and d1 is not d2


def test_live_pg19_sql_pgq_identity_and_binding() -> None:
    _skip_or_fail(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    suffix = uuid.uuid4().hex[:8]
    table = f"{PREFIX}person_{suffix}"
    graph = f"{PREFIX}pgq_{suffix}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{PG19_PORT}/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {table} (id TEXT PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(f"INSERT INTO {table} VALUES ('a1', 'Alice', 30), ('b1', 'Bob', 35)")
            cur.execute(
                f"CREATE PROPERTY GRAPH {graph} VERTEX TABLES ("
                f'{table} KEY (id) LABEL "{PERSON_LABEL}" PROPERTIES (id, name, age))'
            )
        session = Session(uri, dialect="sql_pgq", backend="native", graph_name=graph, pool_size=1)
        disabled = Session(
            uri,
            dialect="sql_pgq",
            backend="native",
            graph_name=graph,
            enable_identity_map=False,
            pool_size=1,
        )
        try:
            _assert_pgq_identity_contract(session, disabled)
        finally:
            disabled.close()
            session.close()
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph}")
            cur.execute(f"DROP TABLE IF EXISTS {table}")
        conn.close()


def test_live_duckpgq_embedded_identity_and_binding() -> None:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
    except Exception as exc:
        con.close()
        message = f"DuckPGQ extension is not available: {exc}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)

    suffix = uuid.uuid4().hex[:8]
    table = f"{PREFIX}duck_person_{suffix}"
    graph = f"{PREFIX}duck_{suffix}"
    try:
        con.execute(f"CREATE TABLE {table} (id VARCHAR PRIMARY KEY, name VARCHAR, age INTEGER)")
        con.execute(f"INSERT INTO {table} VALUES ('a1', 'Alice', 30), ('b1', 'Bob', 35)")
        con.execute(f'CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL "{PERSON_LABEL}")')
        session = Session(bridge=con, dialect="duck_pgq", graph_name=graph)
        disabled = Session(
            bridge=con,
            dialect="duck_pgq",
            graph_name=graph,
            enable_identity_map=False,
        )
        try:
            _assert_pgq_identity_contract(session, disabled)
        finally:
            disabled.close()
            session.close()
    finally:
        con.close()
