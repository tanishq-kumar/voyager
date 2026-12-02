"""Live tests for renamed fields on bulk, ingest, flush, and hydration paths (#515)."""

from __future__ import annotations

import json
import uuid
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Relationship,
    SchemaManager,
    Session,
    VoyagerError,
    node,
    relationship,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
NEO4J_PORT = 7687
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PG19_PORT = 5456


@node("ZzFix515Movie")
class Movie(Node):
    id: Mapped[str] = Field(primary_key=True)
    title: Mapped[str] = Field(name="movie_title")
    year: Mapped[int] = Field(default=2000, name="release_year")


@relationship("ZZ_FIX515_ACTED_IN")
class ActedIn(Relationship):
    role: Mapped[str] = Field(name="character_name")


def _age_json(value: Any) -> Any:
    """Decodes one AGE agtype value represented as a JSON string."""
    if isinstance(value, str):
        try:
            return json.loads(value)
        except json.JSONDecodeError:
            return value
    return value


def _execute_cypher(
    session: Session,
    cypher: str,
    age_graph: str | None,
    columns: str = "res agtype",
) -> Any:
    """Executes Cypher normally, or through AGE's SQL function when needed."""
    if age_graph is None:
        return session.execute(cypher)
    return session.execute(
        f"SELECT * FROM ag_catalog.cypher('{age_graph}', $$ {cypher} $$) AS ({columns});"
    )


def _keys(session: Session, label: str, key: str, age_graph: str | None) -> list[list[str]]:
    rows = _execute_cypher(
        session,
        f"MATCH (n:{label} {{id: '{key}'}}) RETURN keys(n) AS k",
        age_graph,
        columns="k agtype",
    ).all()
    return [_age_json(row["k"]) for row in rows]


def _assert_renamed_keys(
    session: Session, label: str, key: str, age_graph: str | None = None
) -> None:
    rows = _keys(session, label, key, age_graph)
    assert rows, f"{label} {key} was not written"
    assert "release_year" in rows[0]
    assert "movie_title" in rows[0]
    assert "year" not in rows[0]
    assert "title" not in rows[0]


def _exercise_graph_backend(
    uri: str,
    dialect: str,
    graph_name: str | None = None,
    age_graph: str | None = None,
) -> None:
    session = Session(uri, dialect=dialect, graph_name=graph_name)
    try:
        _execute_cypher(session, "MATCH (n:ZzFix515Movie) DETACH DELETE n", age_graph)
        _execute_cypher(session, "MATCH ()-[r:ZZ_FIX515_ACTED_IN]->() DELETE r", age_graph)

        session.run_bulk(
            session.bulk_create(
                Movie,
                [
                    {"id": "a", "title": "Alien", "year": 1979},
                    {"id": "b", "title": "Aliens", "year": 1986},
                ],
            )
        )
        session.run_bulk(
            session.bulk_upsert(
                Movie,
                [{"id": "c", "movie_title": "Prometheus", "release_year": 2012}],
                key_field="id",
            )
        )
        session.run_bulk(
            session.bulk_create_relationships(
                ActedIn,
                [
                    {"from_id": "a", "to_id": "b", "role": "Ripley"},
                    {"from_id": "b", "to_id": "c", "character_name": "Bishop"},
                ],
                from_label="ZzFix515Movie",
                from_key="id",
                to_label="ZzFix515Movie",
                to_key="id",
            )
        )

        for key in ("a", "b", "c"):
            _assert_renamed_keys(session, "ZzFix515Movie", key, age_graph)

        rel_rows = _execute_cypher(
            session,
            "MATCH ()-[r:ZZ_FIX515_ACTED_IN]->() "
            "RETURN keys(r) AS k, r.character_name AS character_name "
            "ORDER BY character_name",
            age_graph,
            columns="k agtype, character_name agtype",
        ).all()
        rel_names = [_age_json(row["character_name"]) for row in rel_rows]
        assert rel_names == ["Bishop", "Ripley"]
        for row in rel_rows:
            keys = _age_json(row["k"])
            assert "character_name" in keys
            assert "role" not in keys

        # Explicit register() must write a new entity even without the identity map.
        flush_session = Session(uri, dialect=dialect, graph_name=graph_name)
        try:
            flush_session.register(Movie(id="f", title="Covenant", year=2017))
            results = flush_session.flush()
            assert sum(result.total_records for result in results) == 1
        finally:
            flush_session.close()

        _assert_renamed_keys(session, "ZzFix515Movie", "f", age_graph)

        # Read the database columns back and hydrate a model from them.
        rows = _execute_cypher(
            session,
            "MATCH (n:ZzFix515Movie {id: 'f'}) "
            "RETURN n.movie_title AS movie_title, n.release_year AS release_year",
            age_graph,
            columns="movie_title agtype, release_year agtype",
        ).all()
        hydrated = Movie(**{key: _age_json(value) for key, value in rows[0].items()})
        assert hydrated.title == "Covenant"
        assert hydrated.year == 2017
        assert hydrated.get("release_year") == 2017
    finally:
        try:
            _execute_cypher(session, "MATCH (n:ZzFix515Movie) DETACH DELETE n", age_graph)
        finally:
            session.close()


def _exercise_ingest(
    session: Session,
    tmp_path: Any,
    age_graph: str | None = None,
    duckdb_con: Any = None,
) -> None:
    import polars as pl

    csv_path = tmp_path / "zz_fix515_movies.csv"
    parquet_path = tmp_path / "zz_fix515_movies.parquet"
    pl.DataFrame({"id": ["d"], "movie_title": ["Resurrection"], "release_year": [1997]}).write_csv(
        csv_path
    )
    pl.DataFrame({"id": ["e"], "title": ["Romulus"], "year": [2024]}).write_parquet(parquet_path)

    session.ingest_csv(csv_path, Movie, mode="create", batch_size=1)
    session.ingest_parquet(parquet_path, Movie, mode="upsert", key_field="id", batch_size=1)

    if duckdb_con is not None:
        assert duckdb_con.execute(
            "SELECT id, movie_title, release_year FROM ZzFix515Movie "
            "WHERE id IN ('d', 'e') ORDER BY id"
        ).fetchall() == [("d", "Resurrection", "1997"), ("e", "Romulus", "2024")]
        return

    for key in ("d", "e"):
        _assert_renamed_keys(session, "ZzFix515Movie", key, age_graph)


@pytest.mark.skipif(
    not is_port_open(HOST, NEO4J_PORT), reason=f"Neo4j is not running on {HOST}:{NEO4J_PORT}"
)
def test_live_neo4j_renamed_fields_across_bulk_paths(tmp_path) -> None:
    uri = f"bolt://neo4j:voyagerpass123@{HOST}:{NEO4J_PORT}"
    _exercise_graph_backend(uri, "cypher")
    session = Session(uri, dialect="cypher")
    try:
        _exercise_ingest(session, tmp_path)
    finally:
        session.execute("MATCH (n:ZzFix515Movie) DETACH DELETE n")
        session.close()


@pytest.mark.skipif(
    not is_port_open(HOST, MEMGRAPH_PORT),
    reason=f"Memgraph is not running on {HOST}:{MEMGRAPH_PORT}",
)
def test_live_memgraph_renamed_fields_across_bulk_paths(tmp_path) -> None:
    uri = f"bolt://{HOST}:{MEMGRAPH_PORT}"
    _exercise_graph_backend(uri, "cypher")
    session = Session(uri, dialect="cypher")
    try:
        _exercise_ingest(session, tmp_path)
    finally:
        session.execute("MATCH (n:ZzFix515Movie) DETACH DELETE n")
        session.close()


@pytest.mark.skipif(
    not is_port_open(HOST, FALKORDB_PORT),
    reason=f"FalkorDB is not running on {HOST}:{FALKORDB_PORT}",
)
def test_live_falkordb_renamed_fields_across_bulk_paths(tmp_path) -> None:
    uri = f"falkordb://{HOST}:{FALKORDB_PORT}"
    _exercise_graph_backend(uri, "falkordb")
    session = Session(uri, dialect="falkordb")
    try:
        _exercise_ingest(session, tmp_path)
    finally:
        session.execute("MATCH (n:ZzFix515Movie) DETACH DELETE n")
        session.close()


@pytest.mark.skipif(
    not is_port_open(HOST, AGE_PORT), reason=f"Apache AGE is not running on {HOST}:{AGE_PORT}"
)
def test_live_age_renamed_fields_across_bulk_paths(tmp_path) -> None:
    psycopg = pytest.importorskip("psycopg")
    graph_name = f"zz_fix515_{uuid.uuid4().hex[:8]}"
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))

        _exercise_graph_backend(uri, "age", graph_name, age_graph=graph_name)

        session = Session(uri, dialect="age", graph_name=graph_name)
        try:
            _exercise_ingest(session, tmp_path, age_graph=graph_name)
        finally:
            session.close()
    finally:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        conn.close()


@pytest.mark.skipif(
    not is_port_open(HOST, PG19_PORT),
    reason=f"PostgreSQL 19 is not running on {HOST}:{PG19_PORT}",
)
def test_live_postgres19_sql_pgq_uses_database_column_names() -> None:
    """SQL/PGQ bulk writes stay explicitly unsupported, and DDL uses the database name."""
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"
    graph_name = f"zz_fix515_pg_{uuid.uuid4().hex[:8]}"
    session = Session(uri, dialect="sql_pgq", graph_name=graph_name)
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.bulk_create(Movie, [{"id": "a", "title": "Alien", "year": 1979}])
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"

        ddl = SchemaManager.generate_pgq_schema_ddl(graph_name, Movie, dialect="postgres")
        movie_ddl = next(statement for statement in ddl if "zzfix515movie" in statement.lower())
        assert "release_year" in movie_ddl
        assert "movie_title" in movie_ddl
    finally:
        session.close()


def test_live_duckdb_renamed_fields_across_bulk_paths(tmp_path) -> None:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        session.run_bulk(
            session.bulk_create(
                Movie,
                [
                    {"id": "a", "title": "Alien", "year": 1979},
                    {"id": "b", "movie_title": "Aliens", "release_year": 1986},
                ],
            )
        )
        session.run_bulk(
            session.bulk_upsert(
                Movie,
                [{"id": "c", "movie_title": "Prometheus", "release_year": 2012}],
                key_field="id",
            )
        )
        session.run_bulk(
            session.bulk_create_relationships(
                ActedIn,
                [
                    {"from_id": "a", "to_id": "b", "role": "Ripley"},
                    {"from_id": "b", "to_id": "c", "character_name": "Bishop"},
                ],
                from_label="ZzFix515Movie",
                from_key="id",
                to_label="ZzFix515Movie",
                to_key="id",
            )
        )

        assert con.execute(
            "SELECT id, movie_title, release_year FROM ZzFix515Movie ORDER BY id"
        ).fetchall() == [
            ("a", "Alien", "1979"),
            ("b", "Aliens", "1986"),
            ("c", "Prometheus", "2012"),
        ]
        columns = [row[1] for row in con.execute("PRAGMA table_info('ZzFix515Movie')").fetchall()]
        assert "release_year" in columns
        assert "movie_title" in columns
        assert "year" not in columns
        assert "title" not in columns

        rel_columns = [
            row[1] for row in con.execute("PRAGMA table_info('zz_fix515_acted_in')").fetchall()
        ]
        assert "character_name" in rel_columns
        assert "role" not in rel_columns
        assert con.execute(
            "SELECT src_id, dst_id, character_name FROM zz_fix515_acted_in ORDER BY src_id"
        ).fetchall() == [("a", "b", "Ripley"), ("b", "c", "Bishop")]

        _exercise_ingest(session, tmp_path, duckdb_con=con)
    finally:
        session.close()
        con.close()
