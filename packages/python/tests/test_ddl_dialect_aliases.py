"""DDL dialect consistency for `SchemaManager` (BH-14 / BH-15).

`generate_ddl` must forward the requested SQL/PGQ flavour, unknown or
unsupported dialects must raise instead of silently emitting Neo4j Cypher, and
the DDL index/constraint/table emitters must accept the same dialect aliases as
query compilation (`duck_pgq`, `postgres_age`, ...).
"""

from __future__ import annotations

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Relationship,
    SchemaManager,
    Session,
    VectorProperty,
    node,
    relationship,
)
from voyager_ogm.bridge import MockBridge

PGQ_ALIASES = ("sql", "sql_pgq", "pgq", "postgres", "postgresql")
DUCKDB_ALIASES = ("duckdb", "duckpgq", "duck_pgq")
AGE_ALIASES = ("age", "apache_age", "postgres_age")
CYPHER_ALIASES = ("cypher", "cypher_25", "opencypher", "neo4j")


@node(label="ZzBh15User")
class ZzBh15User(Node):
    zz_id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field(index=True)
    email: Mapped[str] = Field(unique=True)


@relationship(
    type_name="ZZ_BH15_FOLLOWS",
    source_node=ZzBh15User,
    target_node=ZzBh15User,
)
class ZzBh15Follows(Relationship):
    since: Mapped[int] = Field()


@node(label="ZzBh15Vector")
class ZzBh15Vector(Node):
    zz_id: Mapped[str] = Field(primary_key=True)
    embedding: Mapped[list[float]] = VectorProperty(
        dimensions=4, similarity="cosine", index_name="idx_zzbh15vector_embedding"
    )


def test_generate_ddl_forwards_duckdb_and_postgres_pgq_flavours() -> None:
    for alias in DUCKDB_ALIASES:
        statements = SchemaManager.generate_ddl(ZzBh15User, dialect=alias)
        assert len(statements) == 1
        ddl = statements[0]
        assert ddl.startswith("CREATE PROPERTY GRAPH"), alias
        assert "KEY (" not in ddl, alias
        assert "PROPERTIES (" not in ddl, alias
        assert 'LABEL "ZzBh15User"' in ddl, alias

    for alias in PGQ_ALIASES:
        statements = SchemaManager.generate_ddl(ZzBh15User, dialect=alias)
        assert len(statements) == 1
        ddl = statements[0]
        assert ddl.startswith("CREATE PROPERTY GRAPH"), alias
        assert 'KEY ("zz_id")' in ddl, alias
        assert "PROPERTIES (" in ddl, alias


def test_generate_ddl_still_emits_cypher_for_cypher_aliases() -> None:
    reference = SchemaManager.generate_ddl(ZzBh15User, dialect="cypher")
    assert any("CREATE CONSTRAINT" in statement for statement in reference)
    for alias in CYPHER_ALIASES:
        assert SchemaManager.generate_ddl(ZzBh15User, dialect=alias) == reference, alias


def test_generate_ddl_rejects_unknown_and_unsupported_dialects() -> None:
    for dialect in ("bogus", "unknown-dialect"):
        with pytest.raises(ValueError, match="Unsupported DDL dialect") as error:
            SchemaManager.generate_ddl(ZzBh15User, dialect=dialect)
        assert error.value.code == "UNSUPPORTED_DIALECT"

    for dialect in ("falkordb", "falkor", "age", "apache_age", "postgres_age"):
        with pytest.raises(NotImplementedError, match="does not generate full-schema DDL"):
            SchemaManager.generate_ddl(ZzBh15User, dialect=dialect)


def test_generate_drop_ddl_rejects_unknown_and_unsupported_dialects() -> None:
    for dialect in ("bogus", "unknown-dialect"):
        with pytest.raises(ValueError, match="Unsupported DDL dialect") as error:
            SchemaManager.generate_drop_ddl(ZzBh15User, dialect=dialect)
        assert error.value.code == "UNSUPPORTED_DIALECT"

    for dialect in PGQ_ALIASES + DUCKDB_ALIASES:
        with pytest.raises(NotImplementedError, match="generate_pgq_drop_ddl"):
            SchemaManager.generate_drop_ddl(ZzBh15User, dialect=dialect)

    with pytest.raises(NotImplementedError, match="generate_gql_drop_graph_type_ddl"):
        SchemaManager.generate_drop_ddl(ZzBh15User, dialect="gql")

    for dialect in ("falkordb", "falkor", "age", "apache_age", "postgres_age"):
        with pytest.raises(NotImplementedError, match="does not generate openCypher DROP DDL"):
            SchemaManager.generate_drop_ddl(ZzBh15User, dialect=dialect)


def test_generate_drop_ddl_keeps_cypher_aliases_working() -> None:
    reference = SchemaManager.generate_drop_ddl(ZzBh15User)
    assert any("DROP CONSTRAINT" in statement for statement in reference)
    for alias in CYPHER_ALIASES:
        assert SchemaManager.generate_drop_ddl(ZzBh15User, dialect=alias) == reference, alias


def test_create_and_drop_all_accept_a_cypher_25_session() -> None:
    reference = SchemaManager.generate_ddl(ZzBh15User, dialect="cypher")
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher_25")

    created = SchemaManager.create_all(session, ZzBh15User)
    assert created == reference
    assert any("CREATE CONSTRAINT" in statement for statement in created)

    dropped = SchemaManager.drop_all(session, ZzBh15User)
    assert any("DROP CONSTRAINT" in statement for statement in dropped)

    constraints = SchemaManager.create_constraints(session, ZzBh15User)
    assert constraints
    assert all("CREATE CONSTRAINT" in statement for statement in constraints)

    indexes = SchemaManager.create_indexes(session, ZzBh15User)
    assert indexes
    assert all("CREATE INDEX" in statement for statement in indexes)


def test_index_and_constraint_ddl_accept_duck_pgq_alias() -> None:
    duckdb_indexes = SchemaManager.generate_index_ddl(ZzBh15User, dialect="duckdb")
    duck_pgq_indexes = SchemaManager.generate_index_ddl(ZzBh15User, dialect="duck_pgq")
    assert duck_pgq_indexes == duckdb_indexes
    assert any("CREATE INDEX IF NOT EXISTS" in statement for statement in duck_pgq_indexes)

    duckdb_constraints = SchemaManager.generate_constraint_ddl(ZzBh15User, dialect="duckdb")
    duck_pgq_constraints = SchemaManager.generate_constraint_ddl(ZzBh15User, dialect="duck_pgq")
    assert duck_pgq_constraints == duckdb_constraints
    assert any("CREATE UNIQUE INDEX" in statement for statement in duck_pgq_constraints)


def test_index_ddl_accepts_postgres_age_alias() -> None:
    with pytest.raises(NotImplementedError, match="vector indexes") as age_error:
        SchemaManager.generate_index_ddl(ZzBh15Vector, dialect="age")
    with pytest.raises(NotImplementedError, match="vector indexes") as alias_error:
        SchemaManager.generate_index_ddl(ZzBh15Vector, dialect="postgres_age")
    assert str(alias_error.value) == str(age_error.value)
    assert getattr(age_error.value, "code", None) == "UNSUPPORTED_FEATURE"


def test_table_and_property_graph_ddl_accept_duck_pgq_alias() -> None:
    duckdb_tables = SchemaManager.generate_table_ddl(ZzBh15User, ZzBh15Follows, dialect="duckdb")
    duck_pgq_tables = SchemaManager.generate_table_ddl(
        ZzBh15User, ZzBh15Follows, dialect="duck_pgq"
    )
    assert duck_pgq_tables == duckdb_tables

    duckdb_graph = SchemaManager.generate_pgq_ddl(
        "zz_bh15_graph", ZzBh15User, ZzBh15Follows, dialect="duckdb"
    )
    duck_pgq_graph = SchemaManager.generate_pgq_ddl(
        "zz_bh15_graph", ZzBh15User, ZzBh15Follows, dialect="duck_pgq"
    )
    assert duck_pgq_graph == duckdb_graph
    assert "PROPERTIES (" not in duck_pgq_graph


def test_native_ddl_emitters_reject_unknown_dialects() -> None:
    with pytest.raises(NotImplementedError, match="DDL generation") as index_error:
        SchemaManager.generate_index_ddl(ZzBh15User, dialect="bogus")
    assert getattr(index_error.value, "code", None) == "UNSUPPORTED_DIALECT"

    with pytest.raises(NotImplementedError, match="DDL generation") as table_error:
        SchemaManager.generate_table_ddl(ZzBh15User, dialect="bogus")
    assert getattr(table_error.value, "code", None) == "UNSUPPORTED_DIALECT"


def _duckpgq_connection():
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(
        ":memory:",
        config={
            "autoinstall_known_extensions": "false",
            "autoload_known_extensions": "false",
        },
    )
    try:
        con.execute("LOAD duckpgq;")
        # DuckDB 2.0+ requires a per-connection grammar opt-in in addition to
        # loading the extension.
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
        # Some extension builds load but do not register the CREATE PROPERTY
        # GRAPH grammar yet. Skip instead of failing on an unusable extension.
        con.execute("CREATE TABLE __zz_duckpgq_probe (id BIGINT);")
        con.execute(
            "CREATE PROPERTY GRAPH __zz_duckpgq_probe_graph VERTEX TABLES (__zz_duckpgq_probe);"
        )
        con.execute("DROP PROPERTY GRAPH __zz_duckpgq_probe_graph;")
        con.execute("DROP TABLE __zz_duckpgq_probe;")
    except Exception:
        con.close()
        pytest.skip("duckpgq extension is not available for embedded execution")
    return con


def test_duck_pgq_ddl_executes_on_embedded_duckdb() -> None:
    """The `duck_pgq` alias produces DDL valid for embedded DuckDB + DuckPGQ."""
    con = _duckpgq_connection()
    graph_name = "zz_bh15_graph"
    single_graph_name = "ZzBh15User"
    statements = SchemaManager.generate_table_ddl(ZzBh15User, ZzBh15Follows, dialect="duck_pgq")
    created_graph = False
    created_single_graph = False
    try:
        for statement in statements:
            con.execute(statement)

        # BH-14: generate_ddl forwards the duck_pgq dialect into DuckPGQ DDL.
        single_graph_ddl = SchemaManager.generate_ddl(ZzBh15User, dialect="duck_pgq")[0]
        assert "KEY (" not in single_graph_ddl
        con.execute(single_graph_ddl)
        created_single_graph = True
        single_rows = con.execute(
            f"SELECT * FROM GRAPH_TABLE ({single_graph_name} "
            'MATCH (u IS "ZzBh15User") COLUMNS (u.zz_id AS zz_id))'
        ).fetchall()
        assert single_rows == []

        con.execute(
            SchemaManager.generate_pgq_ddl(
                graph_name, ZzBh15User, ZzBh15Follows, dialect="duck_pgq"
            )
        )
        created_graph = True
        rows = con.execute(
            "SELECT * FROM GRAPH_TABLE (zz_bh15_graph "
            'MATCH (u IS "ZzBh15User") COLUMNS (u.zz_id AS zz_id))'
        ).fetchall()
        assert rows == []
    finally:
        if created_single_graph:
            con.execute(SchemaManager.generate_pgq_drop_ddl(single_graph_name))
        if created_graph:
            con.execute(SchemaManager.generate_pgq_drop_ddl(graph_name))
        con.execute('DROP TABLE IF EXISTS "zz_bh15_follows";')
        con.execute('DROP TABLE IF EXISTS "zzbh15user";')
        con.execute("DROP SEQUENCE IF EXISTS seq_zz_bh15_follows_id;")
        con.close()
