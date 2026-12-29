"""Live Apache AGE checks for the 3-63 character graph-name rule.

Builds queries with the fluent/OGM API and executes Voyager-compiled text
against AGE on PostgreSQL 18, confirming dots, hyphens and mixed case work in
``cypher()`` and in schema-qualified index DDL, while short and trailing-hyphen
names are refused before any server call.
"""

from __future__ import annotations

import os

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    Field,
    FullTextIndex,
    Mapped,
    Node,
    Query,
    Session,
    VoyagerInputValueError,
    create_bridge,
)

HOST = get_test_host()
AGE_PORT = 5455
PG_URI = f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
AGE_URI = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
GRAPH_NAMES = ("zz_identpr4b-a.b", "zz_identpr4b.a", "zz_identpr4b_Mixed")


class ZzIdentpr4bArticle(Node):
    __label__ = "ZzIdentpr4bArticle"
    __fulltext_indexes__ = [
        FullTextIndex(properties=["title", "body"], name="zz_identpr4b_fts", analyzer="english"),
    ]
    id: Mapped[int] = Field(primary_key=True)
    title: Mapped[str] = Field()
    body: Mapped[str] = Field()


def _require_age() -> None:
    if is_port_open(HOST, AGE_PORT, timeout=1.0):
        return
    message = f"Apache AGE is not reachable on {HOST}:{AGE_PORT}"
    required = os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }
    if required:
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
    print(f"[SKIP] {message}")
    pytest.skip(message)


def _connect_age() -> object:
    try:
        import psycopg
    except ImportError:
        pytest.skip("psycopg is required for live Apache AGE tests")

    try:
        return psycopg.connect(PG_URI, autocommit=True, connect_timeout=2)
    except Exception as exc:
        message = f"Failed to connect to Apache AGE: {exc}"
        required = os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
            "1",
            "true",
            "yes",
        }
        if required:
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
        pytest.skip(message)


@pytest.mark.live
@pytest.mark.parametrize("graph_name", GRAPH_NAMES)
def test_live_age_graph_name_works_in_cypher_and_schema_index_ddl(graph_name: str) -> None:
    _require_age()
    raw_conn = _connect_age()
    session = None
    try:
        with raw_conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s", (graph_name,))
            if cur.fetchone() is not None:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))

        article = ZzIdentpr4bArticle.alias("a")
        create_query = Query.create(
            ZzIdentpr4bArticle(id=7, title="Dotted", body="Graph name body"), variable="a"
        ).return_(article.id)
        compiled = create_query.compile("age", graph_name=graph_name)
        assert f"cypher('{graph_name}'," in compiled.statement

        session = Session(
            bridge=create_bridge(AGE_URI),
            dialect="age",
            graph_name=graph_name,
        )
        assert session.graph_name == graph_name
        created = session.execute(create_query)
        assert len(created) == 1
        assert created[0]["id"] == 7

        read_query = Query.match(article).where(article.id == 7).return_(article.title)
        rows = session.execute(read_query).all()
        assert rows == [{"title": "Dotted"}]

        session.create_indexes(ZzIdentpr4bArticle)
        with raw_conn.cursor() as cur:
            cur.execute(
                """
                SELECT schemaname, tablename, indexname
                FROM pg_indexes
                WHERE schemaname = %s AND indexname = %s
                """,
                (graph_name, "zz_identpr4b_fts"),
            )
            found = cur.fetchall()
        assert found == [(graph_name, "ZzIdentpr4bArticle", "zz_identpr4b_fts")]

        session.drop_indexes(ZzIdentpr4bArticle)
        with raw_conn.cursor() as cur:
            cur.execute(
                """
                SELECT indexname FROM pg_indexes
                WHERE schemaname = %s AND indexname = %s
                """,
                (graph_name, "zz_identpr4b_fts"),
            )
            assert cur.fetchall() == []
    finally:
        if session is not None:
            session.close()
        try:
            with raw_conn.cursor() as cur:
                cur.execute("LOAD 'age';")
                cur.execute('SET search_path = ag_catalog, "$user", public;')
                cur.execute("SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s", (graph_name,))
                if cur.fetchone() is not None:
                    cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        finally:
            raw_conn.close()


@pytest.mark.live
def test_live_age_short_and_trailing_hyphen_graph_names_are_refused() -> None:
    _require_age()
    article = ZzIdentpr4bArticle.alias("a")
    for bad_name in ("g2", "zz_identpr4b-", "zz_identpr4b."):
        with pytest.raises(VoyagerInputValueError) as compile_error:
            Query.match(article).compile("age", graph_name=bad_name)
        assert compile_error.value.code == "INVALID_INPUT"
        with pytest.raises(VoyagerInputValueError) as session_error:
            Session(dialect="age", graph_name=bad_name)
        assert session_error.value.code == "INVALID_INPUT"


@pytest.mark.live
def test_live_age_server_rejects_trailing_dot_and_create_bridge_raw_conn_respects_age_rule() -> (
    None
):
    _require_age()
    raw_conn = _connect_age()
    session = None
    graph_name = "zz_identpr4b-a.b"
    try:
        with raw_conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            with pytest.raises(Exception, match="graph name is invalid"):
                cur.execute("SELECT ag_catalog.create_graph(%s);", ("zz_identpr4b.",))

        with pytest.raises(VoyagerInputValueError) as bad_bridge_err:
            create_bridge(raw_conn, graph_name="g2")
        assert bad_bridge_err.value.code == "INVALID_INPUT"

        with raw_conn.cursor() as cur:
            cur.execute("SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s", (graph_name,))
            if cur.fetchone() is not None:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))

        bridge = create_bridge(raw_conn, graph_name=graph_name)
        assert getattr(bridge, "dialect", None) == "age"
        assert getattr(bridge, "graph_name", None) == graph_name

        article = ZzIdentpr4bArticle.alias("a")
        create_query = Query.create(
            ZzIdentpr4bArticle(id=11, title="RawConn", body="Via create_bridge"), variable="a"
        ).return_(article.id)
        session = Session(bridge=bridge)
        assert session.dialect == "age"
        assert session.graph_name == graph_name
        created = session.execute(create_query).all()
        assert created == [{"id": 11}]
    finally:
        if session is not None:
            session.close()
        else:
            raw_conn.close()
        cleanup_conn = _connect_age()
        try:
            with cleanup_conn.cursor() as cur:
                cur.execute("LOAD 'age';")
                cur.execute('SET search_path = ag_catalog, "$user", public;')
                cur.execute("SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s", (graph_name,))
                if cur.fetchone() is not None:
                    cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        finally:
            cleanup_conn.close()
