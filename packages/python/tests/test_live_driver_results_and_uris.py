"""Live checks for native result handling, SQLSTATE mapping and URI decoding."""

from __future__ import annotations

import os
import socket
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any
from urllib.parse import quote

import pytest
from conftest import get_test_host
from voyager_ogm import Session
from voyager_ogm._voyager_rs import NativeClient
from voyager_ogm.errors import VoyagerError

HOST = get_test_host()
PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
FALKOR_PORT = int(os.environ.get("VOYAGER_TEST_FALKORDB_PORT", "6379"))
PG_USER = "postgres"
PG_PASSWORD = "voyagerpass123"
PG_DATABASE = "voyager_graph"


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require(port: int, label: str) -> None:
    if not _port_open(port):
        pytest.skip(f"{label} is not reachable on {HOST}:{port}")


def _pg_uri(port: int) -> str:
    return f"postgresql://{PG_USER}:{PG_PASSWORD}@{HOST}:{port}/{PG_DATABASE}"


def _delete_graph(client: Any, graph: str) -> None:
    import redis

    try:
        client.execute_command("GRAPH.DELETE", graph)
    except redis.ResponseError:
        pass


@contextmanager
def _session(uri: str, backend: str) -> Iterator[Session]:
    session = Session(uri, backend=backend)
    try:
        yield session
    finally:
        session.close()


@pytest.mark.live
def test_native_postgres_execute_rejects_multi_statement_sql_in_every_mode() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    multi = "SELECT 1 AS a; SELECT 2 AS b, 'x'::text AS c"
    with _session(_pg_uri(PG19_PORT), "native") as session:
        rows_error = pytest.raises(VoyagerError, match="single SQL statement")
        with rows_error as rows_exc:
            session.execute(multi).all()
        arrow_error = pytest.raises(VoyagerError, match="single SQL statement")
        with arrow_error as arrow_exc:
            session.execute_to_arrow(multi)
        stream_error = pytest.raises(VoyagerError, match="single SQL statement")
        with stream_error as stream_exc:
            session.stream(multi).all()

    for error in (rows_exc.value, arrow_exc.value, stream_exc.value):
        assert error.code == "EXECUTION_ERROR", error
        assert error.context.get("native_code") == "42601", error
        assert "42601" in str(error), error


@pytest.mark.live
def test_native_postgres_tricky_single_statements_still_run() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    statements = [
        "SELECT 'a;b' AS s",
        "SELECT 'it''s; fine' AS s",
        r"SELECT E'\';' AS s",
        "SELECT 1 AS x$$",
        "SELECT $tag$;$tag$ AS s",
        "SELECT $é$;$é$ AS s",
        "SELECT U&'d;' AS s",
        "-- ;\rSELECT 1 AS n",
        'SELECT 1 AS "a;b"',
        "SELECT 1 /* ; /* ; */ ; */ AS n",
        "SELECT 42;",
    ]
    with _session(_pg_uri(PG19_PORT), "native") as session:
        for statement in statements:
            rows = session.execute(statement).all()
            assert len(rows) == 1, statement


@pytest.mark.live
def test_native_postgres_statement_timeout_reports_timeout() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    client = NativeClient(_pg_uri(PG19_PORT), min_idle=1, max_size=1)
    try:
        client.execute_sync("SET statement_timeout=100")
        with pytest.raises(VoyagerError) as exc_info:
            client.execute_sync("SELECT pg_sleep(5)")
        assert exc_info.value.code == "TIMEOUT", exc_info.value
        assert exc_info.value.context.get("native_code") == "57014", exc_info.value
        client.execute_sync("SET statement_timeout=0")
        assert client.execute_sync("SELECT 1 AS n").records == [{"n": 1}]
    finally:
        client.close()


@pytest.mark.live
@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_duplicate_result_columns_raise_instead_of_dropping_values(backend: str) -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    query = "SELECT 1 AS id, 'left' AS tag, 2 AS id, 'right' AS tag"
    with _session(_pg_uri(PG19_PORT), backend) as session:
        result = session.execute(query)
        assert result.columns == ("id", "tag", "id", "tag")

        with pytest.raises(VoyagerError) as rows_exc:
            result.all()
        assert rows_exc.value.code == "INVALID_INPUT", rows_exc.value
        assert "'id'" in str(rows_exc.value) and "'tag'" in str(rows_exc.value)
        assert "AS " in str(rows_exc.value)

        with pytest.raises(VoyagerError) as polars_exc:
            session.execute_to_polars(query)
        assert polars_exc.value.code == "INVALID_INPUT", polars_exc.value

        for table in (session.execute_to_arrow(query), result.to_arrow()):
            assert table.num_columns == 4
            assert table.column_names == ["id", "tag", "id", "tag"]


@pytest.mark.live
def test_percent_encoded_postgres_role_credentials_authenticate() -> None:
    _require(PG19_PORT, "PostgreSQL 19")
    import psycopg
    from psycopg import sql

    role = f"zz_drvfix_uri_role_{os.getpid()}"
    password = "p@ss/w?rd#x%1"
    admin_dsn = _pg_uri(PG19_PORT)
    try:
        with psycopg.connect(admin_dsn, autocommit=True) as admin:
            admin.execute(sql.SQL("DROP ROLE IF EXISTS {}").format(sql.Identifier(role)))
            admin.execute(
                sql.SQL("CREATE ROLE {} LOGIN PASSWORD {}").format(
                    sql.Identifier(role), sql.Literal(password)
                )
            )
        encoded = quote(password, safe="")
        uri = f"postgresql://{quote(role, safe='')}:{encoded}@{HOST}:{PG19_PORT}/{PG_DATABASE}"
        with _session(uri, "native") as session:
            assert session.execute("SELECT current_user AS role").all() == [{"role": role}]
    finally:
        with psycopg.connect(admin_dsn, autocommit=True) as admin:
            admin.execute(sql.SQL("DROP ROLE IF EXISTS {}").format(sql.Identifier(role)))


@pytest.mark.live
def test_percent_encoded_falkordb_path_selects_the_decoded_graph_name() -> None:
    _require(FALKOR_PORT, "FalkorDB")
    import redis

    graph = f"zz_drvfix space {os.getpid()}"
    encoded = quote(graph, safe="")
    client = redis.Redis(host=HOST, port=FALKOR_PORT)
    try:
        _delete_graph(client, graph)
        with _session(f"falkordb://{HOST}:{FALKOR_PORT}/{encoded}", "native") as session:
            assert session.graph_name == graph
            assert session.execute("RETURN 1 AS n").all() == [{"n": 1}]
        graphs = [
            name.decode() if isinstance(name, bytes) else str(name)
            for name in client.execute_command("GRAPH.LIST")
        ]
        assert graph in graphs, graphs
        assert encoded not in graphs, graphs
    finally:
        _delete_graph(client, graph)
        client.close()


@pytest.mark.live
def test_falkordb_syntax_errors_report_invalid_clause() -> None:
    _require(FALKOR_PORT, "FalkorDB")
    import redis

    graph = f"zz_drvfix_syntax_{os.getpid()}"
    client = redis.Redis(host=HOST, port=FALKOR_PORT)
    try:
        with _session(f"falkordb://{HOST}:{FALKOR_PORT}/{graph}", "native") as session:
            for statement in ("MATCH (n RETURN n", "RETRUN 1", "RETURN"):
                with pytest.raises(VoyagerError) as exc_info:
                    session.execute(statement)
                assert exc_info.value.code == "INVALID_CLAUSE", exc_info.value
    finally:
        _delete_graph(client, graph)
        client.close()
