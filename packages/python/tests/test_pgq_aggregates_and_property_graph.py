"""SQL/PGQ function-form aggregates and DuckDB property-graph creation.

The same aggregate must compile through `fn.sum(...)` and `field.sum()`, and
`SchemaManager.create_property_graph` must emit DuckPGQ DDL for a DuckDB
session. The embedded execution tests skip when the DuckPGQ extension is not
installed locally.
"""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    SchemaManager,
    Session,
    fn,
    node,
    relationship,
)
from voyager_ogm.bridge import MockBridge

pytest.importorskip("duckdb")

GRAPH_NAME = "zz_pgq_aggregate_graph"


@node(label="ZzAggCustomer")
class ZzAggCustomer(Node):
    """Customer vertex for the aggregate/property-graph tests."""

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


@node(label="ZzAggProduct")
class ZzAggProduct(Node):
    """Product vertex for the aggregate/property-graph tests."""

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


@relationship(type_name="ZZ_AGG_PURCHASED", source_node=ZzAggCustomer, target_node=ZzAggProduct)
class ZzAggPurchased(Relationship):
    """Purchase edge carrying the amount the aggregate sums."""

    amount: Mapped[float] = Field()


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


def _seed_duckdb(session: Session) -> None:
    for statement in SchemaManager.generate_table_ddl(
        ZzAggCustomer, ZzAggProduct, ZzAggPurchased, dialect="duckdb"
    ):
        session.execute(statement)
    session.execute("INSERT INTO zzaggcustomer VALUES (1, 'Alice'), (2, 'Bob')")
    session.execute("INSERT INTO zzaggproduct VALUES (10, 'Book'), (20, 'Pen')")
    session.execute(
        "INSERT INTO zz_agg_purchased (src_id, dst_id, amount) VALUES "
        "(1, 10, 12.50), (1, 20, 3.00), (2, 10, 7.50)"
    )


def _function_form_query() -> Query:
    customer = ZzAggCustomer.alias("c")
    product = ZzAggProduct.alias("p")
    purchase = ZzAggPurchased.alias("e")
    return (
        Query.match(customer)
        .to(purchase)
        .node(product)
        .return_(
            product.name.as_("product"),
            fn.sum(purchase.amount).as_("revenue"),
        )
    )


def _method_form_query() -> Query:
    customer = ZzAggCustomer.alias("c")
    product = ZzAggProduct.alias("p")
    purchase = ZzAggPurchased.alias("e")
    return (
        Query.match(customer)
        .to(purchase)
        .node(product)
        .return_(
            product.name.as_("product"),
            purchase.amount.sum().as_("revenue"),
        )
    )


def _create_graph(session: Session) -> str:
    return SchemaManager.create_property_graph(
        session, GRAPH_NAME, ZzAggCustomer, ZzAggProduct, ZzAggPurchased
    )


def test_create_property_graph_defaults_to_postgres_ddl() -> None:
    """A non-DuckDB session keeps the previous PostgreSQL DDL byte-for-byte."""
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="sql_pgq")
    ddl = _create_graph(session)

    expected = SchemaManager.generate_pgq_ddl(
        GRAPH_NAME, ZzAggCustomer, ZzAggProduct, ZzAggPurchased, dialect="postgres"
    )
    assert ddl == expected
    assert "KEY (" in ddl
    assert "PROPERTIES (" in ddl
    assert bridge.executed_queries[0][0] == ddl


def test_create_property_graph_accepts_explicit_duckdb_dialect() -> None:
    """An explicit override selects the DuckPGQ DDL on a non-DuckDB session."""
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="sql_pgq")
    ddl = SchemaManager.create_property_graph(
        session,
        GRAPH_NAME,
        ZzAggCustomer,
        ZzAggProduct,
        ZzAggPurchased,
        dialect="duckdb",
    )

    assert ddl == SchemaManager.generate_pgq_ddl(
        GRAPH_NAME, ZzAggCustomer, ZzAggProduct, ZzAggPurchased, dialect="duckdb"
    )
    assert "PROPERTIES (" not in ddl
    assert '"zzaggcustomer" KEY (' not in ddl
    assert 'LABEL "ZzAggCustomer"' in ddl


def _unordered(rows: list[dict[str, Any]]) -> list[tuple[tuple[str, Any], ...]]:
    """Rows as a sorted list, because the aggregate queries have no ORDER BY."""
    return sorted(tuple(sorted(row.items())) for row in rows)


@pytest.mark.skipif(
    not _duckpgq_available(),
    reason="duckpgq extension is not installed locally; run INSTALL duckpgq FROM community;",
)
def test_duckdb_property_graph_and_function_form_aggregate_match_method_form() -> None:
    """The DuckDB session infers DuckPGQ DDL, then both aggregate forms agree."""
    import duckdb

    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq", graph_name=GRAPH_NAME)
    try:
        _seed_duckdb(session)
        ddl = _create_graph(session)
        assert "PROPERTIES (" not in ddl
        assert '"zzaggcustomer" KEY (' not in ddl

        function_statement = _function_form_query().compile("sql_pgq", graph_name=GRAPH_NAME)
        method_statement = _method_form_query().compile("sql_pgq", graph_name=GRAPH_NAME)

        assert "GROUP BY" in function_statement.statement
        assert "sum(" not in function_statement.statement.lower().split("graph_table", 1)[1]

        function_rows = session.execute(function_statement).all()
        method_rows = session.execute(method_statement).all()
        assert _unordered(function_rows) == _unordered(method_rows)
        assert sorted(function_rows, key=lambda row: row["product"]) == [
            {"product": "Book", "revenue": 20.0},
            {"product": "Pen", "revenue": 3.0},
        ]
    finally:
        session.close()


@pytest.mark.skipif(
    not _duckpgq_available(),
    reason="duckpgq extension is not installed locally; run INSTALL duckpgq FROM community;",
)
def test_duckpgq_function_form_aggregate_all_functions() -> None:
    """`count`, `avg`, `min`, `max`, and `collect` compile like the method form."""
    import duckdb

    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq", graph_name=GRAPH_NAME)
    try:
        _seed_duckdb(session)
        _create_graph(session)

        customer = ZzAggCustomer.alias("c")
        product = ZzAggProduct.alias("p")
        purchase = ZzAggPurchased.alias("e")

        def build(use_function_form: bool) -> Query:
            aggregations: dict[str, Any] = {
                "rows": fn.count(purchase.amount) if use_function_form else purchase.amount.count(),
                "avg_amount": fn.avg(purchase.amount)
                if use_function_form
                else purchase.amount.avg(),
                "min_amount": fn.min(purchase.amount)
                if use_function_form
                else purchase.amount.min(),
                "max_amount": fn.max(purchase.amount)
                if use_function_form
                else purchase.amount.max(),
                "amounts": fn.collect(purchase.amount)
                if use_function_form
                else purchase.amount.collect(),
            }
            return Query.match(customer).to(purchase).node(product).return_(**aggregations)

        function_rows = session.execute(build(True).compile("sql_pgq", graph_name=GRAPH_NAME)).all()
        method_rows = session.execute(build(False).compile("sql_pgq", graph_name=GRAPH_NAME)).all()
        assert _unordered(function_rows) == _unordered(method_rows)
        assert len(function_rows) == 1
        row = function_rows[0]
        assert row["rows"] == 3
        assert row["avg_amount"] == pytest.approx(23.0 / 3.0)
        assert row["min_amount"] == 3.0
        assert row["max_amount"] == 12.5
        assert sorted(row["amounts"]) == [3.0, 7.5, 12.5]
    finally:
        session.close()
