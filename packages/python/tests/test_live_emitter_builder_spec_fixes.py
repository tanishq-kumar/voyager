"""Live parity tests comparing fixes against Neo4j 5.26 across all touched engines."""

from __future__ import annotations

import json
import math
import os
from collections.abc import Iterator
from typing import Any, NoReturn

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Session,
    VoyagerError,
    compile_query_from_spec,
    fn,
    lit,
    map_,
    node,
    prop,
)
from voyager_ogm.expressions import ListLiteralExpr
from voyager_ogm.models import reset_alias_counters

pytestmark = pytest.mark.live

HOST = get_test_host()
PW = os.environ.get("VOYAGER_TEST_PASSWORD", "voyagerpass123")
PG_USER = os.environ.get("VOYAGER_TEST_PG_USER", "postgres")
PG_DB = os.environ.get("VOYAGER_TEST_PG_DB", "voyager_graph")

NEO4J_PORT = int(os.environ.get("VOYAGER_TEST_NEO4J_PORT", "7687"))
MEMGRAPH_PORT = int(os.environ.get("VOYAGER_TEST_MEMGRAPH_PORT", "7688"))
FALKORDB_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))

AGE_GRAPH = "zz_f716_age_graph"
FALKOR_GRAPH = "zz_f716_falkor_graph"
PGQ_GRAPH = "zz_f716_pgq_graph"


@node(label="ZzF716Person")
class ZzF716Person(Node):
    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str | None] = Field(default=None, nullable=True)
    city: Mapped[str | None] = Field(default=None, nullable=True)
    score: Mapped[float] = Field()


def _live_required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def _skip_or_fail(message: str) -> NoReturn:
    if _live_required():
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
    pytest.skip(message)


def _require_port(name: str, port: int) -> None:
    if not is_port_open(HOST, port, timeout=1.0):
        _skip_or_fail(f"{name} not reachable on {HOST}:{port}")


def _normalise_value(val: Any) -> Any:
    if isinstance(val, float) and math.isnan(val):
        return ("nan",)
    if isinstance(val, list):
        return [_normalise_value(v) for v in val]
    if isinstance(val, dict):
        return {k: _normalise_value(v) for k, v in val.items()}
    return val


def _rows(
    session: Session, compiled: Any, params: dict[str, Any] | None = None
) -> list[dict[str, Any]]:
    if isinstance(compiled, dict):
        result = session.execute(compiled["statement"], compiled.get("parameters") or {})
    else:
        result = session.execute(compiled, params)
    return [{k: _normalise_value(v) for k, v in dict(r).items()} for r in result.all()]


@pytest.fixture(autouse=True)
def _reset() -> None:
    reset_alias_counters()


@pytest.fixture
def neo4j_session() -> Iterator[Session]:
    _require_port("Neo4j 5.26", NEO4J_PORT)
    pytest.importorskip("neo4j")
    uri = f"bolt://neo4j:{PW}@{HOST}:{NEO4J_PORT}"
    with Session(uri, dialect="cypher", backend="native") as session:
        session.execute("MATCH (n:ZzF716Person) DETACH DELETE n").all()
        session.execute(
            "CREATE (:ZzF716Person {id: 1, name: 'Alice', city: 'London', score: 1.56}), "
            "(:ZzF716Person {id: 2, city: 'Paris', score: 2.54}), "
            "(:ZzF716Person {id: 3, name: 'Bob', city: 'London', score: 3.14})"
        ).all()
        try:
            yield session
        finally:
            session.execute("MATCH (n:ZzF716Person) DETACH DELETE n").all()


@pytest.fixture
def age_session() -> Iterator[Session]:
    _require_port("Apache AGE", AGE_PORT)
    psycopg = pytest.importorskip("psycopg")
    with psycopg.connect(
        host=HOST, port=AGE_PORT, user=PG_USER, password=PW, dbname=PG_DB, autocommit=True
    ) as conn:
        conn.execute("LOAD 'age';")
        conn.execute('SET search_path = ag_catalog, "$user", public;')
        try:
            conn.execute(f"SELECT drop_graph('{AGE_GRAPH}', true);")
        except Exception:
            pass
        conn.execute(f"SELECT create_graph('{AGE_GRAPH}');")
        conn.execute(
            f"SELECT * FROM cypher('{AGE_GRAPH}', $$ "
            "CREATE (:ZzF716Person {id: 1, name: 'Alice', city: 'London', score: 1.56}), "
            "(:ZzF716Person {id: 2, city: 'Paris', score: 2.54}), "
            "(:ZzF716Person {id: 3, name: 'Bob', city: 'London', score: 3.14}) "
            "$$) AS (v agtype);"
        )
    uri = f"postgresql://{PG_USER}:{PW}@{HOST}:{AGE_PORT}/{PG_DB}"
    with Session(
        uri, dialect="age", backend="native", graph_name=AGE_GRAPH, pool_size=1
    ) as session:
        try:
            yield session
        finally:
            with psycopg.connect(
                host=HOST, port=AGE_PORT, user=PG_USER, password=PW, dbname=PG_DB, autocommit=True
            ) as conn:
                conn.execute("LOAD 'age';")
                conn.execute('SET search_path = ag_catalog, "$user", public;')
                try:
                    conn.execute(f"SELECT drop_graph('{AGE_GRAPH}', true);")
                except Exception:
                    pass


@pytest.fixture
def falkordb_session() -> Iterator[Session]:
    _require_port("FalkorDB", FALKORDB_PORT)
    falkordb = pytest.importorskip("falkordb")
    client = falkordb.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(FALKOR_GRAPH)
    try:
        graph.delete()
    except Exception:
        pass
    graph.query(
        "CREATE (:ZzF716Person {id: 1, name: 'Alice', city: 'London', score: 1.56}), "
        "(:ZzF716Person {id: 2, city: 'Paris', score: 2.54}), "
        "(:ZzF716Person {id: 3, name: 'Bob', city: 'London', score: 3.14})"
    )
    uri = f"falkordb://{HOST}:{FALKORDB_PORT}/{FALKOR_GRAPH}"
    with Session(uri, dialect="falkordb", backend="native") as session:
        try:
            yield session
        finally:
            try:
                client.select_graph(FALKOR_GRAPH).delete()
            except Exception:
                pass


@pytest.fixture
def memgraph_session() -> Iterator[Session]:
    _require_port("Memgraph", MEMGRAPH_PORT)
    pytest.importorskip("neo4j")
    uri = f"bolt://{HOST}:{MEMGRAPH_PORT}"
    with Session(uri, dialect="cypher", backend="native") as session:
        session.execute("MATCH (n:ZzF716Person) DETACH DELETE n").all()
        session.execute(
            "CREATE (:ZzF716Person {id: 1, name: 'Alice', city: 'London', score: 1.56}), "
            "(:ZzF716Person {id: 2, city: 'Paris', score: 2.54}), "
            "(:ZzF716Person {id: 3, name: 'Bob', city: 'London', score: 3.14})"
        ).all()
        try:
            yield session
        finally:
            session.execute("MATCH (n:ZzF716Person) DETACH DELETE n").all()


@pytest.fixture
def pg19_session() -> Iterator[Session]:
    _require_port("PostgreSQL 19 SQL/PGQ", PG19_PORT)
    psycopg = pytest.importorskip("psycopg")
    with psycopg.connect(
        host=HOST, port=PG19_PORT, user=PG_USER, password=PW, dbname=PG_DB, autocommit=True
    ) as conn:
        conn.execute(f"DROP PROPERTY GRAPH IF EXISTS {PGQ_GRAPH} CASCADE")
        conn.execute("DROP TABLE IF EXISTS zz_f716_person CASCADE")
        conn.execute(
            "CREATE TABLE zz_f716_person (id BIGINT PRIMARY KEY, name TEXT, city TEXT, score DOUBLE PRECISION)"
        )
        conn.execute(
            "INSERT INTO zz_f716_person VALUES "
            "(1, 'Alice', 'London', 1.56), (2, NULL, 'Paris', 2.54), (3, 'Bob', 'London', 3.14)"
        )
        conn.execute(
            f'CREATE PROPERTY GRAPH {PGQ_GRAPH} VERTEX TABLES (zz_f716_person LABEL "ZzF716Person")'
        )
    uri = f"postgresql://{PG_USER}:{PW}@{HOST}:{PG19_PORT}/{PG_DB}"
    with Session(
        uri, dialect="sql_pgq", backend="native", graph_name=PGQ_GRAPH, pool_size=1
    ) as session:
        try:
            yield session
        finally:
            with psycopg.connect(
                host=HOST, port=PG19_PORT, user=PG_USER, password=PW, dbname=PG_DB, autocommit=True
            ) as conn:
                conn.execute(f"DROP PROPERTY GRAPH IF EXISTS {PGQ_GRAPH} CASCADE")
                conn.execute("DROP TABLE IF EXISTS zz_f716_person CASCADE")


@pytest.fixture
def duck_session() -> Iterator[Session]:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq")
    except Exception as exc:
        con.close()
        _skip_or_fail(f"DuckPGQ extension is not installed: {exc}")
    con.execute("SET active_grammar_extensions = ['duckpgq']")
    con.execute(
        "CREATE TABLE zz_f716_person (id BIGINT, name VARCHAR, city VARCHAR, score DOUBLE); "
        "INSERT INTO zz_f716_person VALUES "
        "(1, 'Alice', 'London', 1.56), (2, NULL, 'Paris', 2.54), (3, 'Bob', 'London', 3.14); "
        f'CREATE PROPERTY GRAPH {PGQ_GRAPH} VERTEX TABLES (zz_f716_person LABEL "ZzF716Person")'
    )
    with Session(bridge=con, dialect="duck_pgq", graph_name=PGQ_GRAPH) as session:
        try:
            yield session
        finally:
            con.close()


def test_live_fn_count_distinct_parity(
    neo4j_session: Session,
    memgraph_session: Session,
    falkordb_session: Session,
    age_session: Session,
    pg19_session: Session,
    duck_session: Session,
) -> None:
    p = ZzF716Person.alias("p")
    query = Query.match(p).return_(c=fn.count_distinct(p.city))
    expected = _rows(neo4j_session, query.compile("cypher"))
    assert expected == [{"c": 2}]

    assert _rows(memgraph_session, query.compile("cypher")) == expected
    assert _rows(falkordb_session, query.compile("falkordb")) == expected
    assert _rows(age_session, query.compile("age", graph_name=AGE_GRAPH)) == expected
    assert _rows(pg19_session, query.compile("sql_pgq", graph_name=PGQ_GRAPH)) == expected
    assert _rows(duck_session, query.compile("duck_pgq", graph_name=PGQ_GRAPH)) == expected


def test_live_age_not_in_empty_list_keeps_null_rows(
    neo4j_session: Session, age_session: Session
) -> None:
    p = ZzF716Person.alias("p")
    where_q = Query.match(p).where(p.name.not_in([])).return_(id=p.id).order_by(p.id)
    expected = _rows(neo4j_session, where_q.compile("cypher"))
    assert expected == [{"id": 1}, {"id": 2}, {"id": 3}]
    assert _rows(age_session, where_q.compile("age", graph_name=AGE_GRAPH)) == expected

    proj_q = Query.match(p).return_(id=p.id, kept=p.name.not_in([])).order_by(p.id)
    expected_proj = _rows(neo4j_session, proj_q.compile("cypher"))
    assert expected_proj == [
        {"id": 1, "kept": True},
        {"id": 2, "kept": True},
        {"id": 3, "kept": True},
    ]
    assert _rows(age_session, proj_q.compile("age", graph_name=AGE_GRAPH)) == expected_proj


def test_live_age_set_merge_parity(neo4j_session: Session, age_session: Session) -> None:
    w = ZzF716Person.alias("w")
    mutate = (
        Query.match(w)
        .where(w.id == 1)
        .set_merge(w, {"city": "Berlin", "name": None})
        .return_(id=w.id, name=w.name, city=w.city)
    )
    neo_rows = _rows(neo4j_session, mutate.compile("cypher"))
    age_rows = _rows(age_session, mutate.compile("age", graph_name=AGE_GRAPH))
    assert neo_rows == [{"id": 1, "name": None, "city": "Berlin"}]
    assert age_rows == neo_rows


def test_live_query_remove_prop_and_mapped_parity(
    neo4j_session: Session, age_session: Session
) -> None:
    p = ZzF716Person.alias("p")
    rem_prop = (
        Query.match(p).where(p.id == 1).remove(prop("p", "city")).return_(id=p.id, city=p.city)
    )
    assert _rows(neo4j_session, rem_prop.compile("cypher")) == [{"id": 1, "city": None}]
    assert _rows(age_session, rem_prop.compile("age", graph_name=AGE_GRAPH)) == [
        {"id": 1, "city": None}
    ]

    rem_mapped = (
        Query.match(ZzF716Person)
        .where(ZzF716Person.id == 3)
        .remove(ZzF716Person.city)
        .return_(id=ZzF716Person.id, city=ZzF716Person.city)
    )
    assert _rows(neo4j_session, rem_mapped.compile("cypher")) == [{"id": 3, "city": None}]
    assert _rows(age_session, rem_mapped.compile("age", graph_name=AGE_GRAPH)) == [
        {"id": 3, "city": None}
    ]


def test_live_falkordb_round_single_ok_two_arg_refused(
    neo4j_session: Session, falkordb_session: Session
) -> None:
    p = ZzF716Person.alias("p")
    one_arg = Query.match(p).where(p.id == 1).return_(r=fn.round_(p.score))
    assert _rows(falkordb_session, one_arg.compile("falkordb")) == _rows(
        neo4j_session, one_arg.compile("cypher")
    )

    two_arg = Query.match(p).where(p.id == 1).return_(r=fn.round_(p.score, 1))
    assert _rows(neo4j_session, two_arg.compile("cypher")) == [{"r": 1.6}]
    with pytest.raises(VoyagerError) as exc_info:
        two_arg.compile("falkordb")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_live_spec_json_nonfinite_float_roundtrip(neo4j_session: Session) -> None:
    query = Query().return_(
        nan_v=lit(float("nan")), inf_v=lit(float("inf")), ninf_v=lit(float("-inf"))
    )
    spec_doc = json.loads(
        query.to_json(),
        parse_constant=lambda c: (_ for _ in ()).throw(ValueError(f"non-JSON constant {c}")),
    )
    compiled = compile_query_from_spec(spec_doc, "cypher")
    rows = _rows(neo4j_session, compiled)
    assert rows == [{"nan_v": ("nan",), "inf_v": float("inf"), "ninf_v": float("-inf")}]


def test_live_nonfinite_composite_map_and_list_match_official_driver(
    neo4j_session: Session,
) -> None:
    from neo4j import GraphDatabase

    query = Query().return_(
        m=map_(
            {
                "nan": lit(float("nan")),
                "inf": lit(float("inf")),
                "ninf": lit(float("-inf")),
            }
        ),
        xs=ListLiteralExpr([lit(float("nan")), lit(float("inf")), lit(float("-inf"))]),
    )
    compiled = query.compile("cypher")
    assert compiled.parameters == {}
    expected = [
        {
            "m": {"nan": ("nan",), "inf": float("inf"), "ninf": float("-inf")},
            "xs": [("nan",), float("inf"), float("-inf")],
        }
    ]

    voyager_rows = _rows(neo4j_session, compiled)
    driver = GraphDatabase.driver(f"bolt://{HOST}:{NEO4J_PORT}", auth=("neo4j", PW))
    try:
        with driver.session() as session:
            official_rows = [
                {key: _normalise_value(value) for key, value in dict(record).items()}
                for record in session.run(compiled.statement)
            ]
    finally:
        driver.close()

    assert voyager_rows == expected
    assert official_rows == expected
    assert voyager_rows == official_rows


def test_live_relate_embedded_parity() -> None:
    pytest.importorskip("relate")
    with Session("relate://:memory:", dialect="cypher") as session:
        session.execute(
            "CREATE (:ZzF716Person {id: 1, name: 'Alice', city: 'London', score: 1.56}), "
            "(:ZzF716Person {id: 2, city: 'Paris', score: 2.54}), "
            "(:ZzF716Person {id: 3, name: 'Bob', city: 'London', score: 3.14})"
        ).all()
        p = ZzF716Person.alias("p")
        assert _rows(
            session, Query.match(p).return_(c=fn.count_distinct(p.city)).compile("cypher")
        ) == [{"c": 2}]
        assert _rows(
            session,
            Query.match(p)
            .where(p.name.not_in([]))
            .return_(id=p.id)
            .order_by(p.id)
            .compile("cypher"),
        ) == [{"id": 1}, {"id": 2}, {"id": 3}]
        assert _rows(
            session,
            Query.match(p)
            .where(p.id == 1)
            .remove(prop("p", "city"))
            .return_(id=p.id, city=p.city)
            .compile("cypher"),
        ) == [{"id": 1, "city": None}]
        assert _rows(
            session,
            Query.match(ZzF716Person)
            .where(ZzF716Person.id == 3)
            .remove(ZzF716Person.city)
            .return_(id=ZzF716Person.id, city=ZzF716Person.city)
            .compile("cypher"),
        ) == [{"id": 3, "city": None}]
