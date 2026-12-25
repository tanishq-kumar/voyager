"""DuckDB fallback bulk ingest: non-id primary keys and partial merge updates."""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import Field, Mapped, Node, Session, node
from voyager_ogm.models import reset_alias_counters


@node("ZzDuckBulkAccount")
class BulkAccount(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    email: Mapped[str] = Field(default="none@example.com")
    status: Mapped[str] = Field(default="PENDING")


@node("ZzDuckBulkMergeCols")
class BulkMergeCols(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    nickname: Mapped[str | None] = Field()


@node("ZzDuckBulkUnicode")
class BulkUnicode(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    café: Mapped[str] = Field()
    keep: Mapped[str] = Field()


@node("ZzDuckBulkQuoted")
class BulkQuoted(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    order: Mapped[str] = Field()
    keep: Mapped[str] = Field()


@node("ZzDuckBulkIsoGql")
class BulkIsoGql(Node):
    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


@node("ZzDuckCaféLabel")
class BulkCafeLabel(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    note: Mapped[str] = Field()


@node("ZzDuckCaféOne")
class BulkCafeOne(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    one_value: Mapped[str] = Field()


@node("ZzDuckCaféTwo")
class BulkCafeTwo(Node):
    account_code: Mapped[str] = Field(primary_key=True)
    two_value: Mapped[str] = Field()


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def _rows(con: Any, table: str) -> list[tuple[Any, ...]]:
    return con.execute(
        f"SELECT account_code, name, email, status FROM {table} ORDER BY account_code"
    ).fetchall()


def test_bulk_create_auto_created_table_uses_declared_primary_key() -> None:
    """A non-id Field(primary_key=True) becomes the fallback table's primary key."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        plan = session.bulk_create(
            BulkAccount,
            [
                {
                    "account_code": "A1",
                    "name": "Ada",
                    "email": "ada@example.com",
                    "status": "ACTIVE",
                }
            ],
        )
        session.run_bulk(plan)

        assert _rows(con, "ZzDuckBulkAccount") == [
            ("A1", "Ada", "ada@example.com", "ACTIVE"),
        ]
        constraints = con.execute(
            "SELECT constraint_type, constraint_column_names "
            "FROM duckdb_constraints() WHERE table_name = 'ZzDuckBulkAccount'"
        ).fetchall()
        assert any(
            kind == "PRIMARY KEY" and list(cols) == ["account_code"] for kind, cols in constraints
        )
    finally:
        session.close()
        con.close()


def test_bulk_upsert_partial_row_preserves_create_only_and_omitted_columns() -> None:
    """Re-upserting a partial row updates only ON MATCH properties, not defaults/omitted fields."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        session.run_bulk(
            session.bulk_create(
                BulkAccount,
                [
                    {
                        "account_code": "A1",
                        "name": "Ada",
                        "email": "ada@example.com",
                        "status": "ACTIVE",
                    }
                ],
            )
        )

        # name is the only supplied non-key field, so email/status are filled from
        # defaults and marked create-only by bulk_upsert.
        session.run_bulk(
            session.bulk_upsert(
                BulkAccount,
                [{"account_code": "A1", "name": "Ada L."}],
                key_field="account_code",
            )
        )

        assert _rows(con, "ZzDuckBulkAccount") == [
            ("A1", "Ada L.", "ada@example.com", "ACTIVE"),
        ]

        # A new key still receives the create-only defaults.
        session.run_bulk(
            session.bulk_upsert(
                BulkAccount,
                [{"account_code": "A2", "name": "Grace"}],
                key_field="account_code",
            )
        )
        assert _rows(con, "ZzDuckBulkAccount") == [
            ("A1", "Ada L.", "ada@example.com", "ACTIVE"),
            ("A2", "Grace", "none@example.com", "PENDING"),
        ]
    finally:
        session.close()
        con.close()


def test_bulk_upsert_auto_created_table_merges_by_declared_key() -> None:
    """First upsert creates a keyed table and a second upsert updates instead of duplicating."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        session.run_bulk(
            session.bulk_upsert(
                BulkAccount,
                [{"account_code": "A1", "name": "Ada"}],
                key_field="account_code",
            )
        )
        session.run_bulk(
            session.bulk_upsert(
                BulkAccount,
                [{"account_code": "A1", "name": "Ada King"}],
                key_field="account_code",
            )
        )
        assert _rows(con, "ZzDuckBulkAccount") == [
            ("A1", "Ada King", "none@example.com", "PENDING"),
        ]
    finally:
        session.close()
        con.close()


def test_bulk_upsert_mixed_optional_columns_expands_auto_created_table() -> None:
    """Later merge batches with new columns add them instead of failing to bind."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        plan = session.bulk_upsert(
            BulkMergeCols,
            [
                {"account_code": "A1", "name": "Ada"},
                {"account_code": "A2", "name": "Grace", "nickname": "G"},
            ],
            key_field="account_code",
        )
        assert plan.num_batches == 2
        session.run_bulk(plan)
        assert (
            con.execute(
                "SELECT account_code, name, nickname FROM ZzDuckBulkMergeCols ORDER BY account_code"
            ).fetchall()
        ) == [("A1", "Ada", None), ("A2", "Grace", "G")]

        session.run_bulk(
            session.bulk_upsert(
                BulkMergeCols,
                [{"account_code": "A1", "name": "Ada L."}],
                key_field="account_code",
            )
        )
        assert (
            con.execute(
                "SELECT account_code, name, nickname FROM ZzDuckBulkMergeCols ORDER BY account_code"
            ).fetchall()
        ) == [("A1", "Ada L.", None), ("A2", "Grace", "G")]
    finally:
        session.close()
        con.close()


def test_bulk_upsert_partial_row_updates_unicode_property_and_preserves_others() -> None:
    """A partial upsert updates a Unicode property and leaves omitted fields untouched."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        session.run_bulk(
            session.bulk_create(
                BulkUnicode,
                [{"account_code": "A1", "café": "x", "keep": "keep"}],
            )
        )
        session.run_bulk(
            session.bulk_upsert(
                BulkUnicode,
                [{"account_code": "A1", "café": "y"}],
                key_field="account_code",
            )
        )
        assert con.execute(
            "SELECT account_code, café, keep FROM ZzDuckBulkUnicode ORDER BY account_code"
        ).fetchall() == [("A1", "y", "keep")]
    finally:
        session.close()
        con.close()


def test_bulk_upsert_unicode_label_creates_full_label_table() -> None:
    """The compiler-emitted Unicode label becomes the full table name, not an ASCII prefix."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        plan = session.bulk_upsert(
            BulkCafeLabel,
            [{"account_code": "A1", "note": "x"}],
            key_field="account_code",
        )
        assert ":ZzDuckCaféLabel" in plan.statement, plan.statement
        session.run_bulk(plan)

        tables = {row[0] for row in con.execute("SHOW TABLES").fetchall()}
        assert "ZzDuckCaféLabel" in tables
        assert "ZzDuckCaf" not in tables
        assert con.execute(
            'SELECT account_code, note FROM "ZzDuckCaféLabel" ORDER BY account_code'
        ).fetchall() == [("A1", "x")]
    finally:
        session.close()
        con.close()


def test_bulk_upsert_distinct_unicode_labels_keep_separate_tables() -> None:
    """Two labels sharing an ASCII prefix must not write into one fallback table."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        session.run_bulk(
            session.bulk_upsert(
                BulkCafeOne,
                [{"account_code": "A1", "one_value": "one"}],
                key_field="account_code",
            )
        )
        session.run_bulk(
            session.bulk_upsert(
                BulkCafeTwo,
                [{"account_code": "A1", "two_value": "two"}],
                key_field="account_code",
            )
        )

        tables = {row[0] for row in con.execute("SHOW TABLES").fetchall()}
        assert {"ZzDuckCaféOne", "ZzDuckCaféTwo"} <= tables
        assert "ZzDuckCaf" not in tables
        assert con.execute(
            'SELECT account_code, one_value FROM "ZzDuckCaféOne" ORDER BY account_code'
        ).fetchall() == [("A1", "one")]
        assert con.execute(
            'SELECT account_code, two_value FROM "ZzDuckCaféTwo" ORDER BY account_code'
        ).fetchall() == [("A1", "two")]
    finally:
        session.close()
        con.close()


def test_bulk_iso_gql_insert_and_upsert_use_compiled_label_table() -> None:
    """ISO GQL INSERT/UPSERT plans keep their compiled node label as the table name."""
    from voyager_ogm.bridges.duckdb import _bulk_node_label

    duckdb = pytest.importorskip("duckdb")
    for operation in ("create", "upsert"):
        con = duckdb.connect(":memory:")
        session = Session(bridge=con, dialect="duckpgq")
        try:
            if operation == "create":
                plan = session.bulk_create(
                    BulkIsoGql,
                    [{"id": 1, "name": "Ada"}],
                    dialect="iso_gql",
                )
                assert "INSERT (" in plan.statement, plan.statement
            else:
                plan = session.bulk_upsert(
                    BulkIsoGql,
                    [{"id": 1, "name": "Ada"}],
                    key_field="id",
                    dialect="iso_gql",
                )
                assert "UPSERT (" in plan.statement, plan.statement
            assert _bulk_node_label(plan.statement) == "ZzDuckBulkIsoGql"
            session.run_bulk(plan)

            tables = {row[0] for row in con.execute("SHOW TABLES").fetchall()}
            assert "ZzDuckBulkIsoGql" in tables
            assert "entities" not in tables
            assert con.execute("SELECT id, name FROM ZzDuckBulkIsoGql ORDER BY id").fetchall() == [
                (1, "Ada")
            ]
        finally:
            session.close()
            con.close()


def test_bulk_node_label_extraction_handles_quoted_and_unicode_labels() -> None:
    """Label extraction accepts quoted labels with escapes and emits no ASCII truncation."""
    from voyager_ogm.bridges.duckdb import _bulk_node_label

    for statement, expected in [
        ("UNWIND $b AS row MERGE (_n:`Café Label` {id: row.id})", "Café Label"),
        ('UNWIND $b AS row MERGE (_n:"Café Label" {id: row.id})', "Café Label"),
        ("UNWIND $b AS row MERGE (_n:`a``b` {id: row.id})", "a`b"),
        ("UNWIND $b AS row CREATE (_n:ZzCaféLabel) SET _n.name = row.name", "ZzCaféLabel"),
        (
            "SELECT * FROM cypher('g', $$ UNWIND $b AS row MERGE (_n:ZzCaféLabel) $$, %s)",
            "ZzCaféLabel",
        ),
    ]:
        assert _bulk_node_label(statement) == expected, statement


def test_bulk_upsert_partial_row_updates_backtick_quoted_property_and_preserves_others() -> None:
    """A partial upsert updates a compiler-quoted property and leaves omitted fields untouched."""
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:")
    session = Session(bridge=con, dialect="duckpgq")
    try:
        session.run_bulk(
            session.bulk_create(
                BulkQuoted,
                [{"account_code": "A1", "order": "first", "keep": "keep"}],
                dialect="age",
            )
        )
        session.run_bulk(
            session.bulk_upsert(
                BulkQuoted,
                [{"account_code": "A1", "order": "second"}],
                key_field="account_code",
                dialect="age",
            )
        )
        assert con.execute(
            'SELECT account_code, "order", keep FROM ZzDuckBulkQuoted ORDER BY account_code'
        ).fetchall() == [("A1", "second", "keep")]
    finally:
        session.close()
        con.close()
