"""Live FalkorDB constraint tests for nodes and relationships (#336).

Covers SchemaManager.apply_schema, apply_schema_async, create_all, and drop_all
across both the native Redis/FalkorDB driver and the Python FalkorDB bridge:
- UNIQUE constraints with supporting exact-match indexes (created before UNIQUE,
  dropped after UNIQUE)
- MANDATORY constraints for primary keys and explicit nullable=False fields
  (never for inferred non-optional fields or nullable unique fields)
- Enforcement on writes (duplicate unique values and missing mandatory
  properties fail on both nodes and relationships)
- Idempotent re-application and idempotent drop_all
- Coded SCHEMA_ERROR naming label/type and properties when creating over
  conflicting existing data
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    AsyncSession,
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
FALKORDB_PORT = 6379
BACKENDS = ["native", "bridge"]

WRITE_ERRORS: tuple[type[BaseException], ...] = (VoyagerError, ValueError, RuntimeError)
try:
    from redis.exceptions import RedisError
except ImportError:
    pass
else:
    WRITE_ERRORS = (*WRITE_ERRORS, RedisError)


@node(label="ZzDdl336Account")
class ZzDdl336Account(Node):
    account_id: Mapped[str] = Field(primary_key=True)
    email: Mapped[str | None] = Field(unique=True)
    tenant: Mapped[str] = Field(nullable=False)
    nickname: Mapped[str] = Field()
    rank: Mapped[int] = Field(index=True)


@relationship(
    type_name="ZZ_DDL336_TRANSFER",
    source_node=ZzDdl336Account,
    target_node=ZzDdl336Account,
)
class ZzDdl336Transfer(Relationship):
    tx_ref: Mapped[str | None] = Field(unique=True)
    currency: Mapped[str] = Field(nullable=False)
    note: Mapped[str] = Field()
    weight: Mapped[int] = Field(index=True)


@contextmanager
def _falkordb_graph(backend: str) -> Iterator[tuple[Session, Any, str]]:
    if not is_port_open(HOST, FALKORDB_PORT):
        pytest.skip(f"FalkorDB not reachable on {HOST}:{FALKORDB_PORT}")
    falkordb_pkg: Any = pytest.importorskip("falkordb")

    graph_name = f"zz_ddl336_{uuid.uuid4().hex[:8]}"
    client = falkordb_pkg.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)
    uri = f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}"
    session = Session(uri, dialect="falkordb", backend=backend)
    try:
        yield session, graph, graph_name
    finally:
        try:
            session.close()
        finally:
            try:
                graph.delete()
            except Exception:
                pass


def _constraint_rows(graph: Any) -> set[tuple[str, str, tuple[str, ...], str, str]]:
    rows = graph.ro_query(
        "CALL db.constraints() YIELD type, label, properties, entitytype, status"
    ).result_set
    return {
        (
            str(r[0]).upper(),
            str(r[1]),
            tuple(str(p) for p in r[2]),
            str(r[3]).upper(),
            str(r[4]).upper(),
        )
        for r in rows
    }


def _assert_constraints_enforced(session: Session, graph: Any) -> None:
    expected = {
        ("UNIQUE", "ZzDdl336Account", ("account_id",), "NODE", "OPERATIONAL"),
        ("MANDATORY", "ZzDdl336Account", ("account_id",), "NODE", "OPERATIONAL"),
        ("UNIQUE", "ZzDdl336Account", ("email",), "NODE", "OPERATIONAL"),
        ("MANDATORY", "ZzDdl336Account", ("tenant",), "NODE", "OPERATIONAL"),
        ("UNIQUE", "ZZ_DDL336_TRANSFER", ("tx_ref",), "RELATIONSHIP", "OPERATIONAL"),
        ("MANDATORY", "ZZ_DDL336_TRANSFER", ("currency",), "RELATIONSHIP", "OPERATIONAL"),
    }
    rows = _constraint_rows(graph)
    assert rows == expected

    # Valid node inserts: nullable unique `email` and inferred plain `nickname` may be omitted.
    session.execute(
        "CREATE (:ZzDdl336Account {account_id: 'a1', email: 'a1@example.com', tenant: 't1', rank: 1})"
    )
    session.execute("CREATE (:ZzDdl336Account {account_id: 'a2', tenant: 't1', rank: 2})")

    # Duplicate unique node property fails.
    with pytest.raises(WRITE_ERRORS, match="unique constraint violation"):
        session.execute(
            "CREATE (:ZzDdl336Account {account_id: 'a3', email: 'a1@example.com', tenant: 't1'})"
        )

    # Duplicate primary key fails.
    with pytest.raises(WRITE_ERRORS, match="unique constraint violation"):
        session.execute(
            "CREATE (:ZzDdl336Account {account_id: 'a1', email: 'other@example.com', tenant: 't1'})"
        )

    # Missing explicit nullable=False node property fails.
    with pytest.raises(WRITE_ERRORS, match="mandatory constraint violation"):
        session.execute("CREATE (:ZzDdl336Account {account_id: 'a4', email: 'a4@example.com'})")

    # Valid relationship inserts: nullable unique `tx_ref` and inferred `note` may be omitted.
    session.execute(
        "MATCH (a:ZzDdl336Account {account_id: 'a1'}), (b:ZzDdl336Account {account_id: 'a2'}) "
        "CREATE (a)-[:ZZ_DDL336_TRANSFER {tx_ref: 'ref-1', currency: 'USD', weight: 1}]->(b)"
    )
    session.execute(
        "MATCH (a:ZzDdl336Account {account_id: 'a1'}), (b:ZzDdl336Account {account_id: 'a2'}) "
        "CREATE (a)-[:ZZ_DDL336_TRANSFER {currency: 'EUR', weight: 2}]->(b)"
    )

    # Duplicate unique relationship property fails.
    with pytest.raises(WRITE_ERRORS, match="unique constraint violation"):
        session.execute(
            "MATCH (a:ZzDdl336Account {account_id: 'a1'}), (b:ZzDdl336Account {account_id: 'a2'}) "
            "CREATE (a)-[:ZZ_DDL336_TRANSFER {tx_ref: 'ref-1', currency: 'USD'}]->(b)"
        )

    # Missing explicit nullable=False relationship property fails.
    with pytest.raises(WRITE_ERRORS, match="mandatory constraint violation"):
        session.execute(
            "MATCH (a:ZzDdl336Account {account_id: 'a1'}), (b:ZzDdl336Account {account_id: 'a2'}) "
            "CREATE (a)-[:ZZ_DDL336_TRANSFER {tx_ref: 'ref-2'}]->(b)"
        )


@pytest.mark.parametrize("backend", BACKENDS)
@pytest.mark.parametrize("method", ["apply_schema", "create_all"])
def test_live_falkordb_constraints_lifecycle(backend: str, method: str) -> None:
    with _falkordb_graph(backend) as (session, graph, _):
        if method == "apply_schema":
            applied = SchemaManager.apply_schema(session, ZzDdl336Account, ZzDdl336Transfer)
        else:
            applied = SchemaManager.create_all(session, ZzDdl336Account, ZzDdl336Transfer)
        assert any("GRAPH.CONSTRAINT CREATE" in s for s in applied)
        assert any("CREATE INDEX" in s for s in applied)

        _assert_constraints_enforced(session, graph)

        # Re-applying is idempotent.
        if method == "apply_schema":
            SchemaManager.apply_schema(session, ZzDdl336Account, ZzDdl336Transfer)
        else:
            SchemaManager.create_all(session, ZzDdl336Account, ZzDdl336Transfer)
        assert len(_constraint_rows(graph)) == 6

        # drop_all removes all constraints and supporting indexes (and is idempotent).
        dropped = SchemaManager.drop_all(session, ZzDdl336Account, ZzDdl336Transfer)
        assert any("GRAPH.CONSTRAINT DROP" in s for s in dropped)
        assert any("DROP INDEX" in s for s in dropped)
        assert _constraint_rows(graph) == set()
        assert graph.ro_query("CALL db.indexes()").result_set == []

        SchemaManager.drop_all(session, ZzDdl336Account, ZzDdl336Transfer)

        # After dropping, previously violating writes succeed.
        session.execute("CREATE (:ZzDdl336Account {account_id: 'a1', email: 'a1@example.com'})")
        session.execute(
            "MATCH (a:ZzDdl336Account {account_id: 'a1'}), (b:ZzDdl336Account {account_id: 'a2'}) "
            "CREATE (a)-[:ZZ_DDL336_TRANSFER {tx_ref: 'ref-1'}]->(b)"
        )


@pytest.mark.parametrize("backend", BACKENDS)
@pytest.mark.asyncio
async def test_live_falkordb_async_apply_schema(backend: str) -> None:
    if not is_port_open(HOST, FALKORDB_PORT):
        pytest.skip(f"FalkorDB not reachable on {HOST}:{FALKORDB_PORT}")
    falkordb_pkg: Any = pytest.importorskip("falkordb")

    graph_name = f"zz_ddl336_async_{uuid.uuid4().hex[:8]}"
    client = falkordb_pkg.FalkorDB(host=HOST, port=FALKORDB_PORT)
    graph = client.select_graph(graph_name)
    uri = f"falkordb://{HOST}:{FALKORDB_PORT}/{graph_name}"
    session = AsyncSession(uri, dialect="falkordb", backend=backend)
    try:
        applied = await SchemaManager.apply_schema_async(session, ZzDdl336Account, ZzDdl336Transfer)
        assert any("GRAPH.CONSTRAINT CREATE" in s for s in applied)
        assert len(_constraint_rows(graph)) == 6

        with pytest.raises(WRITE_ERRORS, match="mandatory constraint violation"):
            await session.execute("CREATE (:ZzDdl336Account {account_id: 'no-tenant'})")

        await session.drop_constraints(ZzDdl336Account, ZzDdl336Transfer)
        await session.drop_indexes(ZzDdl336Account, ZzDdl336Transfer)
        assert _constraint_rows(graph) == set()
    finally:
        try:
            await session.close()
        finally:
            try:
                graph.delete()
            except Exception:
                pass


@pytest.mark.parametrize("backend", BACKENDS)
def test_live_falkordb_conflicting_data_raises_coded_error(backend: str) -> None:
    @node(label="ZzDdl336DupNode")
    class ZzDdl336DupNode(Node):
        code: Mapped[str] = Field(unique=True)

    @node(label="ZzDdl336MandNode")
    class ZzDdl336MandNode(Node):
        required_prop: Mapped[str] = Field(nullable=False)

    @relationship(
        type_name="ZZ_DDL336_DUP_REL",
        source_node=ZzDdl336DupNode,
        target_node=ZzDdl336DupNode,
    )
    class ZzDdl336DupRel(Relationship):
        rel_code: Mapped[str] = Field(unique=True)

    with _falkordb_graph(backend) as (session, _, _):
        # 1. Existing duplicate node unique value -> FAILED constraint raises SCHEMA_ERROR
        session.execute("CREATE (:ZzDdl336DupNode {code: 'dup'}), (:ZzDdl336DupNode {code: 'dup'})")
        with pytest.raises(VoyagerError) as node_dup_exc:
            SchemaManager.apply_schema(session, ZzDdl336DupNode)
        assert node_dup_exc.value.code == "SCHEMA_ERROR"
        assert "ZzDdl336DupNode" in str(node_dup_exc.value)
        assert "code" in str(node_dup_exc.value)

        # 2. Existing node missing mandatory property -> FAILED constraint raises SCHEMA_ERROR
        session.execute("CREATE (:ZzDdl336MandNode {other: 1})")
        with pytest.raises(VoyagerError) as node_mand_exc:
            SchemaManager.create_all(session, ZzDdl336MandNode)
        assert node_mand_exc.value.code == "SCHEMA_ERROR"
        assert "ZzDdl336MandNode" in str(node_mand_exc.value)
        assert "required_prop" in str(node_mand_exc.value)

        # 3. Existing duplicate relationship unique value -> FAILED constraint raises SCHEMA_ERROR
        session.execute(
            "MATCH (a:ZzDdl336DupNode), (b:ZzDdl336DupNode) "
            "WHERE id(a) < id(b) "
            "CREATE (a)-[:ZZ_DDL336_DUP_REL {rel_code: 'rdup'}]->(b), "
            "(a)-[:ZZ_DDL336_DUP_REL {rel_code: 'rdup'}]->(b)"
        )
        with pytest.raises(VoyagerError) as rel_dup_exc:
            SchemaManager.apply_schema(session, ZzDdl336DupRel)
        assert rel_dup_exc.value.code == "SCHEMA_ERROR"
        assert "ZZ_DDL336_DUP_REL" in str(rel_dup_exc.value)
        assert "rel_code" in str(rel_dup_exc.value)
