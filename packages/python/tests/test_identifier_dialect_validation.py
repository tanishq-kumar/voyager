"""Identifier validation and quoting across Python bridges and helpers."""

from __future__ import annotations

import pytest
from voyager_ogm import Field, Mapped, Node, VoyagerInputValueError, node
from voyager_ogm._voyager_rs import (
    quote_duckdb_ident,
    quote_qualified_sql_ident,
    quote_sql_ident,
)
from voyager_ogm.bridges import validate_graph_name
from voyager_ogm.bridges.falkordb import _parse_falkordb_constraint_command

SPECIAL_PAYLOADS = [
    "a'b",
    'a"b',
    "a`b",
    "a;DROP TABLE t",
    "a--comment",
    "a//comment",
    "a/*comment*/",
    "a(b)",
    "a{b}",
    "a:b",
    "a.b",
    "a$b",
    "a$$b",
    "a\0b",
    "a\nb",
    "a\rb",
    "a\x1cb",
    "a\u0060b",
]


def _assert_invalid_input(message_part: str, func: object, *args: object, **kwargs: object) -> None:
    with pytest.raises(VoyagerInputValueError) as excinfo:
        func(*args, **kwargs)  # type: ignore[operator]
    assert excinfo.value.code == "INVALID_INPUT"
    assert message_part in str(excinfo.value)


def test_validate_graph_name_is_byte_exact_and_dialect_aware() -> None:
    assert validate_graph_name("zz_identpr4a_graph") == "zz_identpr4a_graph"
    assert validate_graph_name("a") == "a"
    assert validate_graph_name("a" * 63) == "a" * 63
    assert validate_graph_name("zz_identpr4a_graph", dialect="age") == "zz_identpr4a_graph"
    assert validate_graph_name("zz_identpr4a_graph", dialect="sql_pgq") == "zz_identpr4a_graph"
    assert validate_graph_name("zz_identpr4a_graph", dialect="duck_pgq") == "zz_identpr4a_graph"
    assert validate_graph_name("zz_identpr4a_graph-a.b", dialect="falkordb") == (
        "zz_identpr4a_graph-a.b"
    )
    assert validate_graph_name("a", dialect="falkordb") == "a"
    assert validate_graph_name("a" * 128, dialect="falkordb") == "a" * 128

    for dialect in (None, "age", "sql_pgq", "duck_pgq"):
        for invalid in [
            "",
            "bad-name",
            "graph.name",
            "1graph",
            "graph\n",
            "graph\r",
            "graph\0",
            " graph",
            "graph ",
            "a" * 64,
            "g'2",
            'g"2',
            "g`2",
            "g;DROP",
        ]:
            _assert_invalid_input(
                "Invalid graph name", validate_graph_name, invalid, dialect=dialect
            )

    for invalid in [
        "",
        "bad-name!",
        "bad name",
        "bad;name",
        "bad'name",
        'bad"name',
        "bad`name",
        "graph\0name",
        "graph\nname",
        "a" * 129,
    ]:
        _assert_invalid_input(
            "Invalid graph name", validate_graph_name, invalid, dialect="falkordb"
        )

    for invalid, type_name in [(None, "NoneType"), (123, "int"), (b"graph", "bytes")]:
        _assert_invalid_input(
            f"Invalid graph name: expected a string, got {type_name}",
            validate_graph_name,
            invalid,
        )

    _assert_invalid_input(
        "Invalid graph dialect: expected a string, got int",
        validate_graph_name,
        "zz_identpr4a_graph",
        dialect=123,
    )


def test_savepoint_name_validation_keeps_main_behavior() -> None:
    from voyager_ogm.bridges.base import _validate_savepoint_name

    assert _validate_savepoint_name("sp_1") == "sp_1"
    assert _validate_savepoint_name("_") == "_"
    assert _validate_savepoint_name("a" * 64) == "a" * 64
    assert _validate_savepoint_name("spé") == "spé"
    for invalid in ["", "1sp", "sp-1", "sp 1", "sp\n", None, 123]:
        with pytest.raises(ValueError) as excinfo:
            _validate_savepoint_name(invalid)  # type: ignore[arg-type]
        assert type(excinfo.value) is ValueError


def test_duckdb_arrow_quote_identifier_keeps_main_lenient_acceptance() -> None:
    from voyager_ogm.bridges._duckdb_arrow import _duckdb_quote_identifier

    assert _duckdb_quote_identifier("") == '""'
    assert _duckdb_quote_identifier("a\0b") == '"a\0b"'
    assert _duckdb_quote_identifier('a"b') == '"a""b"'


def test_postgres_bridge_validates_graph_name_before_io() -> None:
    from voyager_ogm.bridges.postgres import PostgresBridge

    class UntouchedConnection:
        def __getattr__(self, name: str) -> object:
            raise AssertionError(f"connection attribute {name!r} was accessed")

    for bad_name in ["bad-name", "bad\ngraph", "bad'graph", ""]:
        _assert_invalid_input(
            "Invalid graph name", PostgresBridge, UntouchedConnection(), graph_name=bad_name
        )


def test_sql_and_duckdb_quote_helpers_quote_or_reject_before_use() -> None:
    for payload in SPECIAL_PAYLOADS:
        for quote in (quote_sql_ident, quote_duckdb_ident):
            if "\0" in payload:
                _assert_invalid_input("must not contain a NUL byte", quote, payload)
                continue
            quoted = quote(payload)
            assert quoted.startswith('"') and quoted.endswith('"')
            assert quoted == '"' + payload.replace('"', '""') + '"'

    assert quote_sql_ident("My Table") == '"My Table"'
    assert quote_duckdb_ident('a"b') == '"a""b"'

    assert quote_qualified_sql_ident("public.MyTable") == '"public"."MyTable"'
    assert quote_qualified_sql_ident('"MixedCase"') == '"MixedCase"'
    assert quote_qualified_sql_ident('"a""b"') == '"a""b"'
    assert quote_qualified_sql_ident('a."b""c"') == '"a"."b""c"'
    assert quote_qualified_sql_ident("a.b.c") == '"a"."b"."c"'
    assert quote_qualified_sql_ident('"a.b"') == '"""a"."b"""'
    assert quote_qualified_sql_ident('a."b.c"') == '"a"."""b"."c"""'
    assert quote_qualified_sql_ident('"a"b"') == '"""a""b"""'
    for invalid in ["", "a..b", ".a", "a.", "a\0b"]:
        _assert_invalid_input("Invalid alias", quote_qualified_sql_ident, invalid)


def test_falkordb_constraint_parser_rejects_invalid_text_graph_names() -> None:
    assert _parse_falkordb_constraint_command(
        "GRAPH.CONSTRAINT CREATE zz_identpr4a_graph UNIQUE NODE Person PROPERTIES 1 email"
    ) == ("CREATE", "zz_identpr4a_graph", "UNIQUE", "NODE", "Person", ("email",))
    assert _parse_falkordb_constraint_command(
        "GRAPH.CONSTRAINT DROP zz_identpr4a_graph-a.b MANDATORY RELATIONSHIP REL_TYPE PROPERTIES 2 x y"
    ) == ("DROP", "zz_identpr4a_graph-a.b", "MANDATORY", "RELATIONSHIP", "REL_TYPE", ("x", "y"))

    for bad_graph in [
        "bad;graph",
        "bad'graph",
        'bad"graph',
        "bad`graph",
        "bad\0graph",
        "a" * 129,
    ]:
        _assert_invalid_input(
            "Invalid graph name",
            _parse_falkordb_constraint_command,
            f"GRAPH.CONSTRAINT CREATE {bad_graph} UNIQUE NODE Person PROPERTIES 1 email",
        )

    for token in [
        "Person;DROP",
        "Person'x",
        "Pérson",
        "e-mail",
        "1email",
        "a.b",
    ]:
        assert _parse_falkordb_constraint_command(
            f"GRAPH.CONSTRAINT CREATE zz_identpr4a_graph UNIQUE NODE {token} PROPERTIES 1 email"
        ) == ("CREATE", "zz_identpr4a_graph", "UNIQUE", "NODE", token, ("email",))
        assert _parse_falkordb_constraint_command(
            f"GRAPH.CONSTRAINT CREATE zz_identpr4a_graph UNIQUE NODE Person PROPERTIES 1 {token}"
        ) == ("CREATE", "zz_identpr4a_graph", "UNIQUE", "NODE", "Person", (token,))


def test_sqlalchemy_property_graph_and_graph_table_quoting() -> None:
    pytest.importorskip("sqlalchemy")
    from voyager_ogm.sqlalchemy import (
        GraphTableClause,
        PropertyGraph,
        VertexTableDef,
        _quote_ident,
    )

    assert _quote_ident("public.MyTable") == '"public"."MyTable"'
    assert _quote_ident('"MixedCase"') == '"MixedCase"'
    assert _quote_ident('"a""b"') == '"a""b"'
    assert _quote_ident('"a.b"') == '"""a"."b"""'
    assert _quote_ident('a."b.c"') == '"a"."""b"."c"""'
    assert _quote_ident('"a"b"') == '"""a""b"""'
    for bad in ['"bad"; DROP TABLE x --', "bad\nname", "bad;DROP"]:
        quoted = _quote_ident(bad)
        assert quoted.startswith('"') and quoted.endswith('"')
    for invalid in ["", "a..b", ".a", "a.", "a\0b"]:
        _assert_invalid_input("Invalid alias", _quote_ident, invalid)

    graph = PropertyGraph(
        "zz_identpr4a_graph",
        [VertexTableDef("zz_identpr4a_users", label="ZzIdentpr4aUser", key_column="id")],
    )
    assert graph.generate_create_ddl().startswith("CREATE PROPERTY GRAPH zz_identpr4a_graph")
    assert graph.generate_drop_ddl() == "DROP PROPERTY GRAPH IF EXISTS zz_identpr4a_graph;"
    for dialect in ("sql_pgq", "postgres", "duckdb", "duckpgq", "duck_pgq"):
        for bad_name in ["zz_identpr4a_bad-name", "zz_identpr4a_bad'graph", "zz_identpr4a_bad\n"]:
            bad_graph = PropertyGraph(
                bad_name,
                [VertexTableDef("zz_identpr4a_users", label="ZzIdentpr4aUser", key_column="id")],
            )
            _assert_invalid_input(
                "Invalid graph name", bad_graph.generate_create_ddl, dialect=dialect
            )
            _assert_invalid_input(
                "Invalid graph name", bad_graph.generate_drop_ddl, dialect=dialect
            )

    _assert_invalid_input(
        "Invalid graph name",
        GraphTableClause,
        "zz_identpr4a_bad-name",
        "(n:Person)",
        [("id", "n.id")],
    )
    clause = GraphTableClause(
        "zz_identpr4a_graph",
        "(n:Person)",
        [("user id", "n.id"), ('weird"col', "n.name")],
        alias="gt name",
    )
    from sqlalchemy import literal, select

    sql = str(
        select(literal(1)).select_from(clause).compile(compile_kwargs={"literal_binds": True})
    )
    assert "GRAPH_TABLE (zz_identpr4a_graph MATCH (n:Person)" in sql
    assert 'COLUMNS (n.id AS "user id", n.name AS "weird""col")) AS "gt name"' in sql


@node("ZzIdentpr4aQuoted")
class ZzQuotedNode(Node):
    id: Mapped[int] = Field(primary_key=True)


def test_duckdb_execute_bulk_plan_rejects_undeclared_keys_and_quotes_columns() -> None:
    duckdb = pytest.importorskip("duckdb")
    from voyager_ogm.bridges.duckdb import DuckDbBridge
    from voyager_ogm.ingestion import (
        BulkIngestionPlan,
        create_bulk_create_plan,
        create_bulk_create_rel_plan,
    )

    con = duckdb.connect(":memory:")
    bridge = DuckDbBridge(con)
    try:
        node_base = create_bulk_create_plan(ZzQuotedNode, [{"id": 1}], dialect="cypher")
        plan = BulkIngestionPlan(
            statement=node_base.statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"id": 1, 'weird"col': "value", "semi;col": 2}]],
            batch_statements=[node_base.statement],
            column_types={"id": "BIGINT", 'weird"col': "VARCHAR", "semi;col": "BIGINT"},
        )
        result = bridge.execute_bulk(plan)
        assert result.total_batches == 1
        assert result.total_records == 1
        assert con.execute(
            'SELECT "id", "weird""col", "semi;col" FROM "ZzIdentpr4aQuoted"'
        ).fetchall() == [(1, "value", 2)]

        bad_plan = BulkIngestionPlan(
            statement=node_base.statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"id": 2, "undeclared": "x"}]],
            batch_statements=[node_base.statement],
            column_types={"id": "BIGINT"},
        )
        _assert_invalid_input("not declared on the model", bridge.execute_bulk, bad_plan)
        assert con.execute('SELECT "id" FROM "ZzIdentpr4aQuoted"').fetchall() == [(1,)]

        con.execute(
            'CREATE TABLE "zz_identpr4a_rel" '
            '("id" BIGINT, "src_id" BIGINT, "dst_id" BIGINT, "prop""x" BIGINT)'
        )
        rel_base = create_bulk_create_rel_plan(
            "ZZ_IDENTPR4A_REL",
            [{"from_id": 1, "to_id": 2}],
            "ZzIdentpr4aQuoted",
            "id",
            "ZzIdentpr4aQuoted",
            "id",
        )
        rel_plan = BulkIngestionPlan(
            statement=rel_base.statement,
            total_records=1,
            batch_size=1,
            dialect="cypher",
            batches_data=[[{"from_id": 1, "to_id": 2, 'prop"x': 3}]],
            batch_statements=[rel_base.statement],
        )
        result = bridge.execute_bulk(rel_plan)
        assert result.total_batches == 1
        assert result.total_records == 1
        assert con.execute(
            'SELECT "src_id", "dst_id", "prop""x" FROM "zz_identpr4a_rel"'
        ).fetchall() == [(1, 2, 3)]
    finally:
        bridge.close()
        con.close()
