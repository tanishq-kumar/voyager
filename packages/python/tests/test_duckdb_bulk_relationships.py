"""Offline DuckDB relationship bulk ingestion uses the generated edge table.

``bulk_create_relationships`` plans are openCypher ``UNWIND ... MATCH ...
CREATE`` statements, which DuckDB cannot execute. The bridge fallback maps a
batch to the SQL/PGQ edge table that ``SchemaManager.generate_table_ddl(...,
dialect="duckdb")`` emits: ``src_<key>`` / ``dst_<key>`` columns plus the
relationship properties.
"""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Relationship,
    SchemaManager,
    Session,
    node,
    relationship,
)

pytest.importorskip("duckdb")


@node(label="BulkPerson")
class BulkPerson(Node):
    pid: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()


@relationship(
    type_name="BULK_FOLLOWS",
    source_node=BulkPerson,
    target_node=BulkPerson,
)
class BulkFollows(Relationship):
    since: Mapped[int] = Field()


def _connect() -> Any:
    import duckdb

    return duckdb.connect(":memory:")


def _create_generated_schema(con: Any) -> None:
    for statement in SchemaManager.generate_table_ddl(BulkPerson, BulkFollows, dialect="duckdb"):
        con.execute(statement)
    con.execute(
        "INSERT INTO bulkperson (pid, name) VALUES ('a', 'Alice'), ('b', 'Bob'), ('c', 'Cara')"
    )


def _relationship_plan(session: Session) -> Any:
    return session.bulk_create_relationships(
        BulkFollows,
        [
            {"from_pid": "a", "to_pid": "b", "since": 2001},
            {"from_pid": "b", "to_pid": "c", "since": 2002},
        ],
        from_label="BulkPerson",
        from_key="pid",
        to_label="BulkPerson",
        to_key="pid",
    )


def test_relationship_bulk_ingest_writes_generated_edge_table() -> None:
    """The fallback inserts endpoint keys and properties into the DDL edge table."""
    con = _connect()
    session = Session(bridge=con, dialect="duckpgq")
    try:
        _create_generated_schema(con)
        columns = [row[1] for row in con.execute("PRAGMA table_info('bulk_follows')").fetchall()]
        assert columns == ["id", "src_pid", "dst_pid", "since"]

        result = session.run_bulk(_relationship_plan(session))
        assert result.total_records == 2

        assert session.execute(
            "SELECT src_pid, dst_pid, since FROM bulk_follows ORDER BY src_pid"
        ).all() == [
            {"src_pid": "a", "dst_pid": "b", "since": 2001},
            {"src_pid": "b", "dst_pid": "c", "since": 2002},
        ]
    finally:
        session.close()


def test_relationship_bulk_ingest_creates_missing_edge_table() -> None:
    """Without generated DDL the fallback creates the renamed batch layout."""
    con = _connect()
    session = Session(bridge=con, dialect="duckpgq")
    try:
        con.execute("CREATE TABLE bulkperson (pid VARCHAR PRIMARY KEY, name VARCHAR)")
        con.execute("INSERT INTO bulkperson VALUES ('a', 'Alice'), ('b', 'Bob'), ('c', 'Cara')")

        session.run_bulk(_relationship_plan(session))

        assert con.execute(
            "SELECT src_pid, dst_pid, since FROM bulk_follows ORDER BY src_pid"
        ).fetchall() == [("a", "b", 2001), ("b", "c", 2002)]
    finally:
        session.close()


def test_relationship_bulk_ingest_inside_transaction() -> None:
    """The fallback also commits through the DuckDB transaction connection."""
    con = _connect()
    session = Session(bridge=con, dialect="duckpgq")
    try:
        _create_generated_schema(con)
        with session.transaction() as tx:
            session.run_bulk(_relationship_plan(session))
            assert tx.execute("SELECT count(*) AS n FROM bulk_follows").all() == [{"n": 2}]
    finally:
        session.close()
