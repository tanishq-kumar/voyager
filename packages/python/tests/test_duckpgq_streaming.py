"""DuckPGQ ``GRAPH_TABLE`` queries stream on embedded DuckDB.

DuckDB keeps ``active_grammar_extensions`` per connection, so the child cursor
the DuckDB bridge opens for a stream must opt into the DuckPGQ grammar itself.
These tests skip clearly when the DuckPGQ extension is not installed locally.
"""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import Field, Node, Query, Session, node

pytest.importorskip("duckdb")


@node(label="StreamPerson")
class StreamPerson(Node):
    """Single-label model so the compiled query is a plain ``GRAPH_TABLE``."""

    id = Field(primary_key=True)
    name = Field()
    age = Field()


GRAPH_NAME = "zz_stream_person_graph"


def _duckpgq_available() -> bool:
    """Checks whether DuckPGQ is installed locally without downloading it."""
    import duckdb

    con = duckdb.connect(
        ":memory:",
        config={
            "autoinstall_known_extensions": "false",
            "autoload_known_extensions": "false",
        },
    )
    try:
        con.execute("LOAD duckpgq;")
        return True
    except Exception:
        return False
    finally:
        con.close()


def _require_duckpgq() -> None:
    if not _duckpgq_available():
        pytest.skip(
            "duckpgq extension is not installed locally; run INSTALL duckpgq FROM community;"
        )


def _seed_tables(con: Any) -> None:
    con.execute(
        """
        CREATE TABLE streamperson (
            id BIGINT PRIMARY KEY,
            name VARCHAR,
            age INTEGER
        );
        INSERT INTO streamperson VALUES
            (1, 'Alice', 30),
            (2, 'Bob', 25),
            (3, 'Cara', 41);
        """
    )


def _person_query() -> Query:
    person = StreamPerson.alias("p")
    return Query.match(person).return_(name=person.name).order_by(person.name)


def _create_property_graph(session: Session) -> Query:
    session.execute(
        f'CREATE PROPERTY GRAPH {GRAPH_NAME} VERTEX TABLES (streamperson LABEL "StreamPerson")'
    )
    return _person_query()


def test_duckpgq_graph_table_stream_matches_execute_outside_transaction() -> None:
    """A child-cursor stream returns the same GRAPH_TABLE rows as execute()."""
    _require_duckpgq()
    import duckdb

    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq", graph_name=GRAPH_NAME)
    try:
        _seed_tables(con)
        query = _create_property_graph(session)
        compiled = query.compile("sql_pgq", graph_name=GRAPH_NAME)
        expected = session.execute(compiled).all()
        assert expected == [{"name": "Alice"}, {"name": "Bob"}, {"name": "Cara"}]

        with session.stream(compiled, fetch_size=1) as stream:
            assert list(stream.iter_rows()) == expected
    finally:
        session.close()


def test_duckpgq_graph_table_stream_matches_execute_inside_transaction() -> None:
    """The transaction stream uses the transaction connection and matches execute()."""
    _require_duckpgq()
    import duckdb

    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq", graph_name=GRAPH_NAME)
    try:
        _seed_tables(con)
        query = _create_property_graph(session)
        compiled = query.compile("sql_pgq", graph_name=GRAPH_NAME)
        with session.transaction() as tx:
            expected = tx.execute(compiled).all()
            with tx.stream(compiled, fetch_size=1) as stream:
                assert list(stream.iter_rows()) == expected
            assert tx.execute(compiled).all() == expected
    finally:
        session.close()


@pytest.mark.asyncio
async def test_async_duckpgq_graph_table_stream_matches_execute() -> None:
    """AsyncSession streams the same GRAPH_TABLE rows, outside and inside a transaction."""
    _require_duckpgq()
    import duckdb
    from voyager_ogm import AsyncSession

    con = duckdb.connect(":memory:")
    session = AsyncSession(bridge=con, dialect="duckpgq", graph_name=GRAPH_NAME)
    try:
        _seed_tables(con)
        await session.execute(
            f'CREATE PROPERTY GRAPH {GRAPH_NAME} VERTEX TABLES (streamperson LABEL "StreamPerson")'
        )
        query = _person_query()
        compiled = query.compile("sql_pgq", graph_name=GRAPH_NAME)
        expected = (await session.execute(compiled)).all()

        async with session.stream(compiled, fetch_size=1) as stream:
            assert [row async for row in stream.iter_rows()] == expected

        async with session.transaction() as tx:
            assert (await tx.execute(compiled)).all() == expected
            async with tx.stream(compiled, fetch_size=1) as tx_stream:
                assert [row async for row in tx_stream.iter_rows()] == expected
    finally:
        await session.close()
