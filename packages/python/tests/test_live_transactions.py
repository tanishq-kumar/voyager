"""Live regression tests for real database transactions (#177).

Covers Neo4j, Memgraph and Apache AGE through both the Python driver bridge and
the native Rust client. Tests skip automatically when containers are absent.
"""

from __future__ import annotations

import asyncio
import os
import re
from typing import Any

import pytest
from conftest import get_test_host
from conftest import is_port_open as _port_open
from voyager_ogm import AsyncSession, Session

pytestmark = pytest.mark.live

try:
    from neo4j import GraphDatabase

    NEO4J_AVAILABLE = True
except ImportError:
    GraphDatabase = None  # type: ignore[assignment]
    NEO4J_AVAILABLE = False

try:
    import psycopg

    PSYCOPG_AVAILABLE = True
except ImportError:
    psycopg = None  # type: ignore[assignment]
    PSYCOPG_AVAILABLE = False


HOST = get_test_host()
NEO4J_URI = f"bolt://{HOST}:7687"
NEO4J_AUTH = ("neo4j", "voyagerpass123")
MEMGRAPH_URI = f"bolt://{HOST}:7688"
AGE_DSN = (
    f"host={HOST} port=5455 user=postgres password=voyagerpass123 "
    "dbname=voyager_graph connect_timeout=2"
)
AGE_GRAPH = "voyager_tx_graph"


def _count_value(value: Any) -> int:
    """Normalizes an integer or Apache AGE agtype count to a Python int."""
    if isinstance(value, int):
        return value
    if isinstance(value, dict):
        value = next(iter(value.values()), 0)
    match = re.search(r"-?\d+", str(value))
    return int(match.group(0)) if match else 0


class _Harness:
    """Per-engine statements and cleanup helper."""

    def __init__(self, session: Session, engine: str) -> None:
        self.session = session
        self.engine = engine

    def create(self, name: str) -> str:
        """Returns the CREATE statement for one :TxUser node."""
        if self.engine == "age":
            return (
                f"SELECT * FROM ag_catalog.cypher('{AGE_GRAPH}', $$ "
                f"CREATE (:TxUser {{name: '{name}'}}) $$) AS (res agtype);"
            )
        return f"CREATE (:TxUser {{name: '{name}'}})"

    def count(self) -> int:
        """Returns the number of :TxUser nodes visible on the session."""
        if self.engine == "age":
            statement = (
                f"SELECT * FROM ag_catalog.cypher('{AGE_GRAPH}', $$ "
                "MATCH (n:TxUser) RETURN count(n) $$) AS (count agtype);"
            )
        else:
            statement = "MATCH (n:TxUser) RETURN count(n) AS count"
        records = self.session.execute(statement)
        if not records:
            return 0
        record = records[0]
        if isinstance(record, dict):
            return _count_value(next(iter(record.values()), 0))
        return _count_value(record)

    def cleanup(self) -> None:
        """Deletes all :TxUser nodes for this engine."""
        if self.engine == "age":
            self.session.execute(
                f"SELECT * FROM ag_catalog.cypher('{AGE_GRAPH}', $$ "
                "MATCH (n:TxUser) DETACH DELETE n $$) AS (res agtype);"
            )
        else:
            self.session.execute("MATCH (n:TxUser) DETACH DELETE n")


def _ensure_age_graph() -> None:
    """Creates the AGE extension and test graph when they do not exist."""
    assert psycopg is not None
    conn = psycopg.connect(AGE_DSN, autocommit=True)
    try:
        with conn.cursor() as cur:
            cur.execute("CREATE EXTENSION IF NOT EXISTS age;")
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT count(*) FROM ag_graph WHERE name = %s;", (AGE_GRAPH,))
            if _count_value(cur.fetchone()[0]) == 0:
                cur.execute("SELECT create_graph(%s);", (AGE_GRAPH,))
    finally:
        conn.close()


def _make_session(engine: str, path: str) -> Session:
    """Builds a live session for the engine and execution path."""
    if path == "bridge":
        if engine == "neo4j":
            assert GraphDatabase is not None
            driver = GraphDatabase.driver(NEO4J_URI, auth=NEO4J_AUTH, connection_timeout=2.0)
            return Session(bridge=driver, dialect="cypher")
        if engine == "memgraph":
            assert GraphDatabase is not None
            driver = GraphDatabase.driver(MEMGRAPH_URI, auth=("", ""), connection_timeout=2.0)
            return Session(bridge=driver, dialect="cypher")
        assert psycopg is not None
        conn = psycopg.connect(AGE_DSN, autocommit=True)
        return Session(bridge=conn, dialect="cypher")

    if engine == "neo4j":
        uri = f"bolt://neo4j:voyagerpass123@{HOST}:7687?connect_timeout=2"
    elif engine == "memgraph":
        uri = f"bolt://{HOST}:7688?connect_timeout=2"
    else:
        uri = f"age://postgres:voyagerpass123@{HOST}:5455/voyager_graph?connect_timeout=2"
    return Session(bridge=uri, dialect="cypher", backend="native")


def _failing_statement(engine: str) -> str:
    """Returns a statement guaranteed to fail inside a transaction."""
    if engine == "age":
        return "SELECT 1/0;"
    # Syntax error on Neo4j and Memgraph.
    return "MATCH (n RETURN n"


def _require_engine(engine: str) -> None:
    """Skips when the engine container is not reachable."""
    if engine == "neo4j":
        if not NEO4J_AVAILABLE:
            pytest.skip("neo4j driver not installed")
        if not _port_open(HOST, 7687):
            pytest.skip(f"Neo4j container not available on {HOST}:7687")
    elif engine == "memgraph":
        if not NEO4J_AVAILABLE:
            pytest.skip("neo4j driver not installed")
        if not _port_open(HOST, 7688):
            pytest.skip(f"Memgraph container not available on {HOST}:7688")
    else:
        if not PSYCOPG_AVAILABLE:
            pytest.skip("psycopg not installed")
        if not _port_open(HOST, 5455):
            pytest.skip(f"Apache AGE container not available on {HOST}:5455")
        _ensure_age_graph()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph", "age"])
@pytest.mark.parametrize("path", ["bridge", "native"])
def test_live_transaction_rollback_and_commit(engine: str, path: str) -> None:
    """The #177 regression: rollback removes the write, commit persists exactly one."""
    _require_engine(engine)
    session = _make_session(engine, path)
    harness = _Harness(session, engine)
    try:
        harness.cleanup()

        with pytest.raises(RuntimeError, match="boom"):
            with session.transaction():
                session.execute(harness.create("Alice"))
                assert harness.count() == 1, f"{engine}/{path} did not see its own write"
                raise RuntimeError("boom")

        assert harness.count() == 0, f"{engine}/{path} kept the rolled-back :TxUser"

        with session.transaction():
            session.execute(harness.create("Alice"))

        assert harness.count() == 1, f"{engine}/{path} did not commit exactly one :TxUser"
    finally:
        try:
            harness.cleanup()
        finally:
            session.close()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph", "age"])
@pytest.mark.parametrize("path", ["bridge", "native"])
def test_live_failed_statement_clean_exit_raises_and_rolls_back(engine: str, path: str) -> None:
    """A caught statement error makes clean-exit commit raise and lose no data."""
    _require_engine(engine)
    session = _make_session(engine, path)
    harness = _Harness(session, engine)
    try:
        harness.cleanup()

        with pytest.raises(Exception, match="abort"):
            with session.transaction():
                session.execute(harness.create("CleanExitAlice"))
                try:
                    session.execute(_failing_statement(engine))
                except Exception:
                    pass

        assert harness.count() == 0, f"{engine}/{path} committed data after a failed statement"
    finally:
        try:
            harness.cleanup()
        finally:
            session.close()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph", "age"])
@pytest.mark.parametrize("path", ["bridge", "native"])
def test_live_failed_statement_then_write_raises_aborted(engine: str, path: str) -> None:
    """Writes after a failed statement are rejected instead of autocommitting."""
    _require_engine(engine)
    session = _make_session(engine, path)
    harness = _Harness(session, engine)
    try:
        harness.cleanup()

        with pytest.raises(Exception, match="abort"):
            with session.transaction():
                session.execute(harness.create("BeforeFailure"))
                try:
                    session.execute(_failing_statement(engine))
                except Exception:
                    pass
                session.execute(harness.create("AfterFailure"))

        assert harness.count() == 0, f"{engine}/{path} kept a write issued after failure"
        assert session._active_transaction is None
    finally:
        try:
            harness.cleanup()
        finally:
            session.close()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph", "age"])
@pytest.mark.parametrize("path", ["bridge", "native"])
def test_live_failed_statement_original_exception_surfaces(engine: str, path: str) -> None:
    """An uncaught statement error surfaces unchanged and the transaction rolls back."""
    _require_engine(engine)
    session = _make_session(engine, path)
    harness = _Harness(session, engine)
    try:
        harness.cleanup()

        with pytest.raises(Exception) as excinfo:
            with session.transaction():
                session.execute(harness.create("OriginalError"))
                session.execute(_failing_statement(engine))

        assert "aborted" not in str(excinfo.value).lower(), (
            f"{engine}/{path} masked the statement error with a rollback error: {excinfo.value}"
        )
        assert harness.count() == 0, f"{engine}/{path} kept data after an uncaught failure"
    finally:
        try:
            harness.cleanup()
        finally:
            session.close()


@pytest.mark.parametrize("engine", ["neo4j", "memgraph"])
def test_live_bolt_transactions_savepoints_raise(engine: str) -> None:
    """Bolt engines raise a clear error for savepoints."""
    _require_engine(engine)
    session = _make_session(engine, "bridge")
    try:
        with session.transaction() as tx:
            assert not tx.supports_savepoints
            with pytest.raises(RuntimeError, match="savepoint"):
                tx.savepoint("sp_bolt")
    finally:
        session.close()


@pytest.mark.parametrize("path", ["bridge", "native"])
def test_live_age_savepoint_rollback(path: str) -> None:
    """Apache AGE/PostgreSQL savepoints roll back only the nested write."""
    _require_engine("age")
    session = _make_session("age", path)
    harness = _Harness(session, "age")
    try:
        harness.cleanup()

        with session.transaction() as tx:
            session.execute(harness.create("Committed"))
            try:
                with tx.savepoint("sp_tx"):
                    session.execute(harness.create("NestedRollback"))
                    raise RuntimeError("nested failure")
            except RuntimeError:
                pass
            assert tx.is_active
            assert harness.count() == 1

        assert harness.count() == 1
    finally:
        try:
            harness.cleanup()
        finally:
            session.close()


PG19_PORT = int(os.environ.get("VOYAGER_TEST_PG19_PORT", "5456"))
PG19_TABLE = "zz_tx_456_users"


def _require_live_async_engine(engine: str) -> str:
    """Skips if the requested live engine is unreachable and returns its native URI."""
    if engine == "neo4j":
        if not _port_open(HOST, 7687):
            pytest.skip(f"Neo4j container not available on {HOST}:7687")
        return f"bolt://neo4j:voyagerpass123@{HOST}:7687?connect_timeout=2"
    if engine == "pg19":
        if not _port_open(HOST, PG19_PORT):
            pytest.skip(f"PostgreSQL 19 container not available on {HOST}:{PG19_PORT}")
        return f"postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph?connect_timeout=2"
    raise ValueError(f"Unsupported engine: {engine}")


async def _async_setup_and_cleanup(
    session: AsyncSession, engine: str, create_table: bool = False
) -> None:
    if engine == "neo4j":
        await session.execute("MATCH (n:ZzTx456User) DETACH DELETE n")
        return
    if create_table:
        await session.execute(f"DROP TABLE IF EXISTS {PG19_TABLE}")
        await session.execute(f"CREATE TABLE {PG19_TABLE} (name TEXT PRIMARY KEY)")
    else:
        await session.execute(f"DROP TABLE IF EXISTS {PG19_TABLE}")


async def _async_insert(session: AsyncSession, engine: str, name: str, via_tx: Any = None) -> None:
    target = via_tx if via_tx is not None else session
    if engine == "neo4j":
        await target.execute("CREATE (:ZzTx456User {name: $name})", {"name": name})
    else:
        await target.execute(f"INSERT INTO {PG19_TABLE} (name) VALUES ($name)", {"name": name})


async def _async_names(session: AsyncSession, engine: str) -> set[str]:
    if engine == "neo4j":
        rows = (await session.execute("MATCH (n:ZzTx456User) RETURN n.name AS name")).all()
    else:
        rows = (await session.execute(f"SELECT name FROM {PG19_TABLE}")).all()
    return {str(row["name"]) for row in rows}


@pytest.mark.asyncio
@pytest.mark.parametrize("engine", ["neo4j", "pg19"])
async def test_live_async_concurrent_tasks_do_not_hijack_and_all_commit(engine: str) -> None:
    """Live #456 regression on Neo4j and PG19: task isolation, N concurrent tx, and serialized statements."""
    uri = _require_live_async_engine(engine)
    dialect = "cypher" if engine == "neo4j" else "sql_pgq"
    session = AsyncSession(uri, dialect=dialect, backend="native", pool_size=8)
    try:
        await _async_setup_and_cleanup(session, engine, create_table=True)

        # 1. Task 2 execute() must not join Task 1's open transaction.
        tx1_open = asyncio.Event()
        task2_done = asyncio.Event()

        async def task1() -> None:
            with pytest.raises(RuntimeError, match="abort_tx1"):
                async with session.transaction():
                    await _async_insert(session, engine, "zz_tx1_rolled_back")
                    tx1_open.set()
                    await task2_done.wait()
                    raise RuntimeError("abort_tx1")

        async def task2() -> None:
            await tx1_open.wait()
            await _async_insert(session, engine, "zz_task2_autocommit")
            task2_done.set()

        await asyncio.gather(task1(), task2())
        assert await _async_names(session, engine) == {"zz_task2_autocommit"}

        # 2. N concurrent tasks each open and commit their own transaction on one AsyncSession.
        task_count = 4
        open_count = 0
        all_open = asyncio.Event()

        async def worker(idx: int) -> None:
            nonlocal open_count
            async with session.transaction():
                open_count += 1
                if open_count == task_count:
                    all_open.set()
                await all_open.wait()
                await _async_insert(session, engine, f"zz_concurrent_{idx}_a")
                await asyncio.sleep(0.01)
                await _async_insert(session, engine, f"zz_concurrent_{idx}_b")

        await asyncio.gather(*(worker(i) for i in range(task_count)))
        expected = {"zz_task2_autocommit"}
        for i in range(task_count):
            expected.add(f"zz_concurrent_{i}_a")
            expected.add(f"zz_concurrent_{i}_b")
        assert await _async_names(session, engine) == expected

        # 3. Concurrent statements on one AsyncTransaction are serialized safely.
        async with session.transaction() as tx:
            await asyncio.gather(
                _async_insert(session, engine, "zz_serial_1"),
                _async_insert(session, engine, "zz_serial_2", via_tx=tx),
                _async_insert(session, engine, "zz_serial_3"),
                _async_insert(session, engine, "zz_serial_4", via_tx=tx),
            )
        expected.update({"zz_serial_1", "zz_serial_2", "zz_serial_3", "zz_serial_4"})
        assert await _async_names(session, engine) == expected
    finally:
        try:
            await _async_setup_and_cleanup(session, engine, create_table=False)
        finally:
            await session.close()


@pytest.mark.parametrize("backend", ["native", "bridge"])
def test_live_pg19_savepoint_rollback_from_failed_state_sync(backend: str) -> None:
    """Case 6 (#507): rollback_to_savepoint recovers from FAILED state and commits on PG19."""
    from voyager_ogm import VoyagerError

    uri = _require_live_async_engine("pg19")
    if backend == "bridge" and not PSYCOPG_AVAILABLE:
        pytest.skip("psycopg not installed")
    if backend == "bridge":
        assert psycopg is not None
        expected_div_err: type[BaseException] = psycopg.errors.DivisionByZero
    else:
        expected_div_err = VoyagerError
    session = Session(uri, dialect="sql_pgq", backend=backend)
    table = "zz_fix507_sp_sync"
    try:
        session.execute(f"DROP TABLE IF EXISTS {table}")
        session.execute(f"CREATE TABLE {table} (id INT PRIMARY KEY)")
        with session.transaction() as tx:
            tx.execute(f"INSERT INTO {table} VALUES (1)")
            tx.create_savepoint("sp1")
            tx.execute(f"INSERT INTO {table} VALUES (2)")
            with pytest.raises(expected_div_err):
                tx.execute("SELECT 1 / 0")
            assert tx.state == "FAILED"
            tx.rollback_to_savepoint("sp1")
            assert tx.state == "ACTIVE"
            assert tx.is_active is True
            tx.execute(f"INSERT INTO {table} VALUES (3)")

        rows = session.execute(f"SELECT id FROM {table} ORDER BY id").all()
        assert rows == [{"id": 1}, {"id": 3}]

        # Also verify `with tx.savepoint(...)` context manager recovery.
        with session.transaction() as tx:
            with pytest.raises(expected_div_err):
                with tx.savepoint("sp2"):
                    tx.execute(f"INSERT INTO {table} VALUES (4)")
                    tx.execute("SELECT 1 / 0")
            assert tx.state == "ACTIVE"
            tx.execute(f"INSERT INTO {table} VALUES (5)")

        rows = session.execute(f"SELECT id FROM {table} ORDER BY id").all()
        assert rows == [{"id": 1}, {"id": 3}, {"id": 5}]
    finally:
        try:
            session.execute(f"DROP TABLE IF EXISTS {table}")
        finally:
            session.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("backend", ["native", "bridge"])
async def test_live_pg19_savepoint_rollback_from_failed_state_async(backend: str) -> None:
    """Case 6 (#507): async rollback_to_savepoint recovers from FAILED state and commits on PG19."""
    from voyager_ogm import VoyagerError

    uri = _require_live_async_engine("pg19")
    if backend == "bridge" and not PSYCOPG_AVAILABLE:
        pytest.skip("psycopg not installed")
    if backend == "bridge":
        assert psycopg is not None
        expected_div_err: type[BaseException] = psycopg.errors.DivisionByZero
    else:
        expected_div_err = VoyagerError
    session = AsyncSession(uri, dialect="sql_pgq", backend=backend)
    table = "zz_fix507_sp_async"
    try:
        await session.execute(f"DROP TABLE IF EXISTS {table}")
        await session.execute(f"CREATE TABLE {table} (id INT PRIMARY KEY)")
        async with session.transaction() as tx:
            await tx.execute(f"INSERT INTO {table} VALUES (1)")
            await tx.create_savepoint("sp1")
            await tx.execute(f"INSERT INTO {table} VALUES (2)")
            with pytest.raises(expected_div_err):
                await tx.execute("SELECT 1 / 0")
            assert tx.state == "FAILED"
            await tx.rollback_to_savepoint("sp1")
            assert tx.state == "ACTIVE"
            assert tx.is_active is True
            await tx.execute(f"INSERT INTO {table} VALUES (3)")

        rows = (await session.execute(f"SELECT id FROM {table} ORDER BY id")).all()
        assert rows == [{"id": 1}, {"id": 3}]
    finally:
        try:
            await session.execute(f"DROP TABLE IF EXISTS {table}")
        finally:
            await session.close()


def test_live_pg19_bridge_tx_stream_open_failure_marks_failed() -> None:
    """Case 5 (#507): PostgresBridgeTransaction.stream() open failure marks tx FAILED."""
    from voyager_ogm import VoyagerTransactionError

    uri = _require_live_async_engine("pg19")
    if not PSYCOPG_AVAILABLE:
        pytest.skip("psycopg not installed")
    assert psycopg is not None
    session = Session(uri, dialect="sql_pgq", backend="bridge")
    try:
        with pytest.raises(VoyagerTransactionError):
            with session.transaction() as tx:
                with pytest.raises(psycopg.errors.UndefinedTable):
                    tx.stream("SELECT * FROM zz_fix507_nonexistent_table")
                assert tx.state == "FAILED"
                assert tx.is_active is False

        with session.transaction() as tx:
            with pytest.raises(psycopg.errors.UndefinedTable):
                tx.stream("SELECT * FROM zz_fix507_nonexistent_table")
            assert tx.state == "FAILED"
            tx.rollback()
            assert tx.state == "ROLLED_BACK"
    finally:
        session.close()
