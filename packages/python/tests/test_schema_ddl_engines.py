"""Schema DDL regression tests for vector types, idempotence, quoting and PGQ."""

from __future__ import annotations

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    SchemaManager,
    VectorProperty,
    VoyagerError,
    node,
    relationship,
)
from voyager_ogm.schema import _is_idempotent_ddl_error
from voyager_ogm.schema_export import diff_schemas, export_schema


def test_vector_columns_use_engine_storage_types() -> None:
    @node(label="ZzSchemaDdlVec")
    class ZzSchemaDdlVec(Node):
        id: Mapped[str] = Field(primary_key=True)
        embedding: Mapped[list[float]] = VectorProperty(dimensions=4)

    postgres = SchemaManager.generate_table_ddl(ZzSchemaDdlVec, dialect="postgres")[0]
    assert '"embedding" vector(4)' in postgres
    duckdb = SchemaManager.generate_table_ddl(ZzSchemaDdlVec, dialect="duckdb")[0]
    assert '"embedding" FLOAT[4]' in duckdb


def test_relationship_vector_property_emits_a_vector_index() -> None:
    @node(label="ZzSchemaDdlRelNode")
    class ZzSchemaDdlRelNode(Node):
        id: Mapped[str] = Field(primary_key=True)

    @relationship(
        type_name="ZZ_SCHEMADDL_REL_VEC",
        source_node=ZzSchemaDdlRelNode,
        target_node=ZzSchemaDdlRelNode,
    )
    class ZzSchemaDdlRelVec(Relationship):
        embedding: Mapped[list[float]] = VectorProperty(dimensions=4, index_name="rel_vec_idx")

    cypher = SchemaManager.generate_index_ddl(ZzSchemaDdlRelVec, dialect="cypher")
    assert any(
        "CREATE VECTOR INDEX rel_vec_idx IF NOT EXISTS FOR ()-[r:ZZ_SCHEMADDL_REL_VEC]-() "
        "ON (r.embedding)" in stmt
        for stmt in cypher
    )
    duckdb = SchemaManager.generate_index_ddl(ZzSchemaDdlRelVec, dialect="duckdb")
    assert any("USING HNSW" in stmt for stmt in duckdb)
    memgraph = SchemaManager.generate_index_ddl(ZzSchemaDdlRelVec, dialect="memgraph")
    assert any("CREATE VECTOR EDGE INDEX" in stmt for stmt in memgraph)


def test_relationship_vector_search_uses_the_relationship_procedure() -> None:
    @node(label="ZzSchemaDdlSearchNode")
    class ZzSchemaDdlSearchNode(Node):
        id: Mapped[str] = Field(primary_key=True)

    @relationship(
        type_name="ZZ_SCHEMADDL_SEARCH_REL",
        source_node=ZzSchemaDdlSearchNode,
        target_node=ZzSchemaDdlSearchNode,
    )
    class ZzSchemaDdlSearchRel(Relationship):
        embedding: Mapped[list[float]] = VectorProperty(dimensions=4, index_name="rel_search_idx")

    compiled = Query.vector_search(ZzSchemaDdlSearchRel, [0.1, 0.2, 0.3, 0.4], k=5).compile()
    assert compiled.statement == (
        "CALL db.index.vector.queryRelationships($__v0, $__v1, $__v2) "
        "YIELD relationship AS node, score"
    )
    assert compiled.parameters["__v0"] == "rel_search_idx"


def test_age_vector_indexes_are_rejected() -> None:
    @node(label="ZzSchemaDdlAgeVec")
    class ZzSchemaDdlAgeVec(Node):
        id: Mapped[str] = Field(primary_key=True)
        embedding: Mapped[list[float]] = VectorProperty(dimensions=4)

    with pytest.raises(NotImplementedError, match="vector indexes"):
        SchemaManager.generate_index_ddl(ZzSchemaDdlAgeVec, dialect="age")
    with pytest.raises(NotImplementedError, match="vector indexes"):
        SchemaManager.generate_drop_index_ddl(ZzSchemaDdlAgeVec, dialect="age")


def test_cypher_ddl_quotes_special_identifiers() -> None:
    @node(label="Zz SchemaDdl Space")
    class ZzSchemaDdlSpace(Node):
        id: Mapped[str] = Field(primary_key=True, name="zz id")
        other: Mapped[str] = Field(unique=True, name="zz other")

    statements = SchemaManager.generate_cypher_ddl(ZzSchemaDdlSpace)
    joined = "\n".join(statements)
    assert "FOR (n:`Zz SchemaDdl Space`)" in joined
    assert "n.`zz id`" in joined
    assert "n.`zz other`" in joined


def test_pgq_rejects_keyless_nodes_and_polymorphic_endpoints() -> None:
    @node(label="ZzSchemaDdlNoKey")
    class ZzSchemaDdlNoKey(Node):
        name: Mapped[str] = Field()

    with pytest.raises(VoyagerError, match="requires a primary key"):
        SchemaManager.generate_pgq_schema_ddl(
            "zz_schemaddl_nokey_graph", ZzSchemaDdlNoKey, dialect="postgres"
        )

    @node(label="ZzSchemaDdlPolyA")
    class ZzSchemaDdlPolyA(Node):
        id: Mapped[str] = Field(primary_key=True)

    @node(label="ZzSchemaDdlPolyB")
    class ZzSchemaDdlPolyB(Node):
        id: Mapped[str] = Field(primary_key=True)

    @relationship(
        type_name="ZZ_SCHEMADDL_POLY",
        source_labels=["ZzSchemaDdlPolyA", "ZzSchemaDdlPolyB"],
        target_labels=["ZzSchemaDdlPolyA", "ZzSchemaDdlPolyB"],
    )
    class ZzSchemaDdlPoly(Relationship):
        weight: Mapped[float] = Field()

    with pytest.raises(NotImplementedError, match="multiple source or target labels"):
        SchemaManager.generate_table_ddl(
            ZzSchemaDdlPolyA, ZzSchemaDdlPolyB, ZzSchemaDdlPoly, dialect="postgres"
        )


def test_pgq_emits_every_node_label_and_diff_detects_a_missing_one() -> None:
    @node(labels=["ZzSchemaDdlMlA", "ZzSchemaDdlMlB"])
    class ZzSchemaDdlMultiLabel(Node):
        id: Mapped[str] = Field(primary_key=True)

    ddl = "\n".join(
        SchemaManager.generate_pgq_schema_ddl(
            "zz_schemaddl_ml_graph", ZzSchemaDdlMultiLabel, dialect="postgres"
        )
    )
    assert 'LABEL "ZzSchemaDdlMlA" LABEL "ZzSchemaDdlMlB"' in ddl

    declared = export_schema([ZzSchemaDdlMultiLabel])
    observed = export_schema([ZzSchemaDdlMultiLabel])
    observed["source"] = {
        "kind": "observed",
        "engine": "postgres19",
        "server_version": None,
        "edition": None,
        "database": "voyager_graph",
        "sample_size": None,
    }
    observed["confidence"] = "catalog"
    observed["nodes"][0]["labels"] = ["ZzSchemaDdlMlA"]
    changes = diff_schemas(declared, observed, engine="postgres19")["changes"]
    assert any(
        change["kind"] == "add_node" and change["target"] == "ZzSchemaDdlMlB" for change in changes
    ), changes


def test_idempotent_ddl_errors_cover_sql_and_duckdb() -> None:
    class _DuplicateError(Exception):
        pass

    class _MissingError(Exception):
        pass

    assert _is_idempotent_ddl_error(
        _DuplicateError('relation "uq_t_code" already exists'), dialect="postgres", is_drop=False
    )
    assert _is_idempotent_ddl_error(
        _MissingError('index "idx" does not exist'), dialect="postgres", is_drop=True
    )
    assert _is_idempotent_ddl_error(
        _DuplicateError("a FTS index already exists on table 'main.t'"),
        dialect="duckdb",
        is_drop=False,
    )
    assert _is_idempotent_ddl_error(
        _MissingError("a FTS index does not exist on table 'main.t'"),
        dialect="duckdb",
        is_drop=True,
    )
    assert not _is_idempotent_ddl_error(
        _DuplicateError("permission denied"), dialect="postgres", is_drop=False
    )
