"""Live tests for ``CompiledQuery.for_psycopg()`` on Apache AGE and SQL/PGQ.

Every case compiles one fluent query and runs the same compiled object through a
direct psycopg cursor, ``Session`` on the bridge backend, and ``Session`` on the
native backend. The rows must match.
"""

from __future__ import annotations

import importlib
import json
import os
import subprocess
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from test_live_migrations import _live_required
from voyager_ogm import (
    Field,
    Mapped,
    NativeClient,
    Node,
    Query,
    Session,
    VoyagerError,
    node,
    param,
)
from voyager_ogm.bridge import PostgresBridge
from voyager_ogm.schema import SchemaManager

pytestmark = pytest.mark.live

HOST = get_test_host()
AGE_PORT = 5455
PG19_PORT = 5456
AGE_URI = f"age://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
AGE_DSN = (
    f"host={HOST} port={AGE_PORT} user=postgres password=voyagerpass123 "
    "dbname=voyager_graph connect_timeout=2"
)
PG19_BASE = f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"
PG19_DSN = (
    f"host={HOST} port={PG19_PORT} user=postgres password=voyagerpass123 "
    "dbname=voyager_graph connect_timeout=2"
)


class HelperAgePerson(Node):
    __label__ = "Zz615jPerson"

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


@node("Zz615jPgqPerson")
class HelperPgqPerson(Node):
    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


def _require_psycopg(port: int, label: str) -> Any:
    """Returns psycopg, skipping an unreachable engine unless live tests are required."""
    required = _live_required()
    try:
        psycopg = importlib.import_module("psycopg")
    except ImportError as exc:
        message = f"psycopg could not be imported: {exc}"
        if required:
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)
    if not is_port_open(HOST, port, timeout=1.0):
        message = f"{label} is not reachable on {HOST}:{port}"
        if required:
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
        pytest.skip(message)
    return psycopg


def _cli_binary() -> str:
    """Returns the built ``voyager`` CLI, skipping (or failing) when it is absent."""
    override = os.environ.get("VOYAGER_CLI_BIN")
    if override:
        return override
    candidate = Path(__file__).resolve().parents[3] / "target" / "debug" / "voyager"
    if candidate.is_file():
        return str(candidate)
    message = (
        f"voyager CLI binary not found at {candidate}; build it with "
        "`cargo build -p voyager-cli` or set VOYAGER_CLI_BIN"
    )
    if _live_required():
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}")
    pytest.skip(message)


def _decode(value: Any) -> Any:
    """Decodes AGE agtype text while leaving ordinary SQL text untouched."""
    if isinstance(value, str):
        try:
            return json.loads(value)
        except (json.JSONDecodeError, ValueError):
            return value
    return value


def _rows_key(rows: list[dict[str, Any]]) -> list[tuple[tuple[str, Any], ...]]:
    """Normalizes rows for comparison across agtype and native typed values."""
    return sorted(
        tuple(sorted((key, _decode(value)) for key, value in row.items())) for row in rows
    )


def _direct_rows(
    connection: Any, compiled: Any, parameters: Mapping[str, object] | None = None
) -> list[dict[str, Any]]:
    """Runs the helper output on a raw psycopg cursor and returns named rows."""
    statement, bound = compiled.for_psycopg(parameters)
    with connection.cursor() as cursor:
        cursor.execute(statement, bound)
        columns = [str(description[0]) for description in cursor.description or ()]
        return [dict(zip(columns, row, strict=False)) for row in cursor.fetchall()]


def _session_rows(
    session: Session, compiled: Any, parameters: dict[str, Any] | None = None
) -> list[dict[str, Any]]:
    """Runs the same compiled object through a Voyager session."""
    return list(session.execute(compiled, parameters).records)


def _assert_lanes_agree(
    connection: Any,
    bridge: Session,
    native: Session,
    compiled: Any,
    parameters: dict[str, Any] | None = None,
) -> list[tuple[tuple[str, Any], ...]]:
    """Asserts direct psycopg, bridge and native return the same rows."""
    expected = _rows_key(_direct_rows(connection, compiled, parameters))
    assert _rows_key(_session_rows(bridge, compiled, parameters)) == expected
    assert _rows_key(_session_rows(native, compiled, parameters)) == expected
    return expected


@contextmanager
def _age_live() -> Iterator[tuple[Any, Session, Session, str]]:
    """Creates an Apache AGE graph with rows, then drops it."""
    psycopg = _require_psycopg(AGE_PORT, "Apache AGE")
    graph = f"zz_615j_pct_{uuid.uuid4().hex[:10]}"
    raw = psycopg.connect(AGE_DSN, autocommit=True)
    bridge: Session | None = None
    native: Session | None = None
    try:
        with raw.cursor() as cursor:
            cursor.execute("LOAD 'age';")
            cursor.execute('SET search_path = ag_catalog, "$user", public;')
            cursor.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        bridge = Session(AGE_URI, dialect="age", graph_name=graph, backend="bridge")
        for identifier, name, age in (
            (1, "Alice", 25),
            (2, "pct%fmt%s", 29),
            (3, "Bob", 20),
            (4, "Carol", 21),
        ):
            bridge.execute(
                Query.create(HelperAgePerson(id=identifier, name=name, age=age)).return_(
                    HelperAgePerson.id
                )
            )
        native = Session(AGE_URI, dialect="age", graph_name=graph, backend="native")
        yield raw, bridge, native, graph
    finally:
        for session in (bridge, native):
            if session is not None:
                session.close()
        try:
            with raw.cursor() as cursor:
                cursor.execute("LOAD 'age';")
                cursor.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        finally:
            raw.close()


def test_live_age_for_psycopg_matches_bridge_and_native() -> None:
    """Direct psycopg through the helper returns the same AGE rows as both Voyager backends."""
    with _age_live() as (raw, bridge, native, graph):
        person = HelperAgePerson.alias("p")
        cases = [
            (
                "modulo",
                Query.match(person).where(person.age % 4 == 1).return_(person.name, person.age),
                None,
                3,
            ),
            (
                "percent-value",
                Query.match(person)
                .where(person.name == "pct%fmt%s")
                .return_(person.name, person.age),
                None,
                1,
            ),
            (
                "no-params",
                Query.match(person).return_(person.name, remainder=(person.age % person.age)),
                None,
                4,
            ),
            (
                "pagination",
                Query.match(person)
                .where(person.age % 4 == 1)
                .return_(person.name, person.age)
                .order_by(person.name)
                .skip(1)
                .limit(2),
                None,
                2,
            ),
            (
                "runtime-where",
                Query.match(person)
                .where(person.age > param("min"))
                .return_(person.name, person.age),
                {"min": 22},
                2,
            ),
            (
                "runtime-pagination",
                Query.match(person)
                .return_(person.name)
                .order_by(person.name)
                .skip(param("off"))
                .limit(param("lim")),
                {"off": 1, "lim": 2},
                2,
            ),
        ]
        for label, query, parameters, expected_count in cases:
            compiled = query.compile("age", graph_name=graph)
            statement, bound = compiled.for_psycopg(parameters)
            if parameters is None and not compiled.parameters:
                assert bound is None, label
                assert "%s" not in statement, label
            else:
                assert isinstance(bound, tuple) and len(bound) == 1, label
                assert "%s" in statement, label
            rows = _assert_lanes_agree(raw, bridge, native, compiled, parameters)
            assert len(rows) == expected_count, label


def test_live_age_for_psycopg_refuses_missing_runtime_parameter() -> None:
    """The helper and both sessions raise ``INVALID_INPUT`` for a missing name."""
    with _age_live() as (_, bridge, native, graph):
        person = HelperAgePerson.alias("p")
        compiled = (
            Query.match(person)
            .where(person.age > param("min"))
            .return_(person.name)
            .compile("age", graph_name=graph)
        )

        client = NativeClient(AGE_URI, age=True)
        try:
            with pytest.raises(VoyagerError) as client_error:
                client.execute_sync(compiled.statement, {})
        finally:
            client.close()

        with pytest.raises(VoyagerError) as helper_error:
            compiled.for_psycopg()
        with pytest.raises(VoyagerError) as bridge_error:
            bridge.execute(compiled)
        with pytest.raises(VoyagerError) as native_error:
            native.execute(compiled)

        assert helper_error.value.code == "INVALID_INPUT"
        assert bridge_error.value.code == helper_error.value.code
        assert native_error.value.code == helper_error.value.code
        assert client_error.value.code == helper_error.value.code
        assert "$min" in str(helper_error.value)
        assert "$min" in str(bridge_error.value)
        assert "$min" in str(native_error.value)
        assert "$min" in str(client_error.value)


def test_live_age_cli_refuses_unbound_body_name(tmp_path: Path) -> None:
    """``voyager exec --compiled`` fails with ``INVALID_INPUT`` for an unbound AGE body name."""
    with _age_live() as (_, _, _, graph):
        person = HelperAgePerson.alias("p")
        compiled = (
            Query.match(person)
            .where(person.age > param("min"))
            .return_(person.name)
            .compile("age", graph_name=graph)
        )
        document = {
            "statement": compiled.statement,
            "parameters": compiled.parameters,
            "contains_mutation": False,
            "contains_destructive_mutation": False,
        }
        path = tmp_path / "age_unbound.json"
        path.write_text(json.dumps(document), encoding="utf-8")

        result = subprocess.run(
            [
                _cli_binary(),
                "exec",
                "--uri",
                AGE_URI,
                "--graph-name",
                graph,
                "--dialect",
                "age",
                "--compiled",
                str(path),
                "-f",
                "json",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )

        assert result.returncode != 0, result.stdout
        payload = json.loads(result.stderr)
        assert payload["code"] == "INVALID_INPUT", payload
        assert "$min" in payload["message"], payload


@contextmanager
def _pgq_live() -> Iterator[tuple[Any, Session, Session, str]]:
    """Creates a SQL/PGQ property graph with rows, then drops it."""
    psycopg = _require_psycopg(PG19_PORT, "PostgreSQL 19 SQL/PGQ")
    graph = f"zz_615j_pgq_{uuid.uuid4().hex[:10]}"
    table = "zz615jpgqperson"
    raw = psycopg.connect(PG19_DSN, autocommit=True)
    admin = psycopg.connect(PG19_DSN, autocommit=True)
    bridge: Session | None = None
    native: Session | None = None
    try:
        with admin.cursor() as cursor:
            cursor.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph} CASCADE")
            cursor.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE')
        for statement in SchemaManager.generate_pgq_schema_ddl(
            graph, HelperPgqPerson, dialect="postgres"
        ):
            with admin.cursor() as cursor:
                cursor.execute(statement)
        with admin.cursor() as cursor:
            cursor.execute(
                f'INSERT INTO "{table}" (id, name, age) VALUES '
                "(1, 'Alice', 25), (2, 'pct%fmt%s', 29), (3, 'Bob', 20), (4, 'Carol', 21)"
            )
        bridge = Session(bridge=PostgresBridge(raw, dialect="sql_pgq"), dialect="sql_pgq")
        native = Session(f"{PG19_BASE}?graph={graph}", dialect="sql_pgq", backend="native")
        yield raw, bridge, native, graph
    finally:
        for session in (native, bridge):
            if session is not None:
                session.close()
        try:
            with admin.cursor() as cursor:
                cursor.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph} CASCADE")
                cursor.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE')
        finally:
            admin.close()
            if not raw.closed:
                raw.close()


def test_live_sql_pgq_for_psycopg_matches_bridge_and_native() -> None:
    """Direct psycopg through the helper returns the same SQL/PGQ rows as both Voyager backends."""
    with _pgq_live() as (raw, bridge, native, graph):
        person = HelperPgqPerson.alias("p")
        cases = [
            (
                "modulo",
                Query.match(person).where(person.age % 4 == 1).return_(person.name, person.age),
                None,
                3,
            ),
            (
                "no-params",
                Query.match(person).return_(person.name, remainder=(person.age % person.age)),
                None,
                4,
            ),
            (
                "runtime-where",
                Query.match(person)
                .where(person.age > param("min"))
                .return_(person.name, person.age),
                {"min": 22},
                2,
            ),
            (
                "runtime-pagination",
                Query.match(person)
                .return_(person.name)
                .order_by(person.name)
                .skip(param("off"))
                .limit(param("lim")),
                {"off": 1, "lim": 2},
                2,
            ),
        ]
        for label, query, parameters, expected_count in cases:
            compiled = query.compile("sql_pgq", graph_name=graph)
            statement, bound = compiled.for_psycopg(parameters)
            if parameters is None and not compiled.parameters:
                assert bound is None, label
                assert "%s" not in statement, label
            else:
                assert isinstance(bound, list), label
                assert "%s" in statement, label
            rows = _assert_lanes_agree(raw, bridge, native, compiled, parameters)
            assert len(rows) == expected_count, label


def test_live_sql_pgq_for_psycopg_refuses_missing_runtime_parameter() -> None:
    """The helper and both sessions raise ``INVALID_INPUT`` for a missing name."""
    with _pgq_live() as (_, bridge, native, graph):
        person = HelperPgqPerson.alias("p")
        compiled = (
            Query.match(person)
            .where(person.age > param("min"))
            .return_(person.name)
            .compile("sql_pgq", graph_name=graph)
        )

        with pytest.raises(VoyagerError) as helper_error:
            compiled.for_psycopg()
        with pytest.raises(VoyagerError) as bridge_error:
            bridge.execute(compiled)
        with pytest.raises(VoyagerError) as native_error:
            native.execute(compiled)

        assert helper_error.value.code == "INVALID_INPUT"
        assert bridge_error.value.code == helper_error.value.code
        assert native_error.value.code == helper_error.value.code
        assert "$min" in str(helper_error.value)
        assert "$min" in str(bridge_error.value)
        assert "$min" in str(native_error.value)
