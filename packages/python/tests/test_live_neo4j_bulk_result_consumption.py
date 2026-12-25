"""Neo4j bridge execute_bulk must consume results so deferred statement errors surface."""

from __future__ import annotations

import os
import socket
import uuid

import pytest
from conftest import get_test_host
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    Query,
    Session,
    VoyagerError,
    create_bridge,
    ident,
    node,
)
from voyager_ogm.bridge import Neo4jBoltBridge
from voyager_ogm.ingestion import BulkIngestionPlan

pytestmark = pytest.mark.live

HOST = get_test_host()
PORT = 7687
PW = "voyagerpass123"


def _require_neo4j() -> None:
    try:
        with socket.create_connection((HOST, PORT), timeout=1.5):
            return
    except OSError:
        message = f"Neo4j is not reachable on {HOST}:{PORT}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _uri() -> str:
    return f"bolt://neo4j:{PW}@{HOST}:{PORT}"


@node("ZzBulkReturnNode")
class BulkReturnNode(Node):
    id: Mapped[int] = Field(primary_key=True)


def _compiled_bulk_return_query() -> str:
    return (
        Query.unwind("batch", "row")
        .create(BulkReturnNode.alias("n"))
        .return_(value=ident("row.bad.missing"))
        .compile("cypher")
        .statement
    )


def test_execute_bulk_consumes_return_errors() -> None:
    """A runtime error raised while draining a bulk RETURN fails the call and rolls back."""
    _require_neo4j()
    neo4j = pytest.importorskip("neo4j")
    from neo4j.exceptions import Neo4jError

    label = f"Zz718BulkErr_{uuid.uuid4().hex[:8]}"
    driver = neo4j.GraphDatabase.driver(f"bolt://{HOST}:{PORT}", auth=("neo4j", PW))
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="neo4j")
    statement = (
        f"UNWIND $batch AS row CREATE (n:{label} {{id: row.id}}) RETURN row.bad.missing AS value"
    )
    try:
        with pytest.raises(Neo4jError) as exc_info:
            session.execute(statement, {"batch": [{"id": 1, "bad": 1}]})
        assert "map" in str(exc_info.value).lower() or "type" in str(exc_info.value).lower()

        bridge_session = Session(_uri(), dialect="neo4j", backend="bridge")
        try:
            plan = BulkIngestionPlan(
                statement=statement,
                total_records=1,
                batch_size=1,
                dialect="cypher",
                batches_data=[[{"id": 1, "bad": 1}]],
            )
            with pytest.raises(VoyagerError):
                bridge_session.run_bulk(plan)
        finally:
            bridge_session.close()

        count = session.execute(f"MATCH (n:{label}) RETURN count(n) AS total").first()
        assert count == {"total": 0}
    finally:
        session.execute(f"MATCH (n:{label}) DETACH DELETE n")
        session.close()
        driver.close()


def test_compiled_bulk_return_query_consumes_results() -> None:
    """Voyager-compiled bulk statement with RETURN surfaces deferred errors on both paths."""
    _require_neo4j()
    neo4j = pytest.importorskip("neo4j")
    from neo4j.exceptions import Neo4jError

    statement = _compiled_bulk_return_query()
    assert "UNWIND $batch AS row CREATE" in statement
    assert "RETURN row.bad.missing AS value" in statement
    driver = neo4j.GraphDatabase.driver(f"bolt://{HOST}:{PORT}", auth=("neo4j", PW))
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="neo4j")
    try:
        with pytest.raises(Neo4jError):
            session.execute(statement, {"batch": [{"id": 1, "bad": 1}]})
        bridge_session = Session(_uri(), dialect="neo4j", backend="bridge")
        try:
            plan = BulkIngestionPlan(
                statement=statement,
                total_records=1,
                batch_size=1,
                dialect="cypher",
                batches_data=[[{"id": 1, "bad": 1}]],
            )
            with pytest.raises(VoyagerError):
                bridge_session.run_bulk(plan)
        finally:
            bridge_session.close()
        count = session.execute("MATCH (n:ZzBulkReturnNode) RETURN count(n) AS total").first()
        assert count == {"total": 0}
    finally:
        session.execute("MATCH (n:ZzBulkReturnNode) DETACH DELETE n")
        session.close()
        driver.close()


@pytest.mark.asyncio
async def test_compiled_bulk_return_query_async_and_transaction_mark_failed() -> None:
    """Async bulk and explicit transactions surface errors from a Voyager-compiled RETURN."""
    _require_neo4j()
    pytest.importorskip("neo4j")
    statement = _compiled_bulk_return_query()
    plan = BulkIngestionPlan(
        statement=statement,
        total_records=1,
        batch_size=1,
        dialect="cypher",
        batches_data=[[{"id": 1, "bad": 1}]],
    )
    session = AsyncSession(_uri(), dialect="neo4j", backend="bridge")
    try:
        with pytest.raises(VoyagerError):
            await session.run_bulk(plan)
        tx = session.transaction()
        await tx.begin()
        with pytest.raises(VoyagerError):
            await session.run_bulk(plan)
        assert tx.state == "FAILED"
        await tx.rollback()
    finally:
        await session.close()
        cleanup = create_bridge(_uri())
        try:
            cleanup.execute("MATCH (n:ZzBulkReturnNode) DETACH DELETE n")
        finally:
            cleanup.close()


@pytest.mark.asyncio
async def test_async_execute_bulk_consumes_return_errors() -> None:
    """Async bulk execution also drains results and fails its transaction."""
    _require_neo4j()
    pytest.importorskip("neo4j")
    statement = "UNWIND $batch AS row CREATE (n:Zz718BulkAsync) RETURN row.bad.missing AS value"
    plan = BulkIngestionPlan(
        statement=statement,
        total_records=1,
        batch_size=1,
        dialect="cypher",
        batches_data=[[{"bad": 1}]],
    )
    session = AsyncSession(_uri(), dialect="neo4j", backend="bridge")
    try:
        with pytest.raises(VoyagerError):
            await session.run_bulk(plan)
        tx = session.transaction()
        await tx.begin()
        with pytest.raises(VoyagerError):
            await session.run_bulk(plan)
        assert tx.state == "FAILED"
        await tx.rollback()
    finally:
        await session.close()
        cleanup = create_bridge(_uri())
        try:
            cleanup.execute("MATCH (n:Zz718BulkAsync) DETACH DELETE n")
        finally:
            cleanup.close()


def test_execute_bulk_deferred_error_marks_transaction_failed() -> None:
    """Inside an explicit transaction the deferred bulk error must fail the transaction."""
    _require_neo4j()
    neo4j = pytest.importorskip("neo4j")
    from neo4j.exceptions import Neo4jError

    driver = neo4j.GraphDatabase.driver(f"bolt://{HOST}:{PORT}", auth=("neo4j", PW))
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="neo4j")
    statement = "UNWIND $batch AS row CREATE (n:Zz718BulkTx) RETURN row.bad.missing AS value"
    try:
        session.execute("MATCH (n:Zz718BulkTx) DETACH DELETE n")
        plan = BulkIngestionPlan(
            statement=statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"bad": 1}]],
        )
        tx = session.transaction()
        with pytest.raises((VoyagerError, Neo4jError)):
            session.run_bulk(plan)
        assert tx.state == "FAILED"
        with pytest.raises(VoyagerError):
            tx.commit()
        count = session.execute("MATCH (n:Zz718BulkTx) RETURN count(n) AS total").first()
        assert count == {"total": 0}
    finally:
        session.execute("MATCH (n:Zz718BulkTx) DETACH DELETE n")
        session.close()
        driver.close()
