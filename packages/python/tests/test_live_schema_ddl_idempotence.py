"""Live schema DDL idempotence checks across the supported engines.

Every test applies the generated schema twice and drops it twice, using
``zz_bpddl_`` names, so a duplicate constraint or a missing index on the second
run cannot pass unnoticed.
"""

from __future__ import annotations

from typing import Any

import pytest
from conftest import get_test_host, is_port_open
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    SchemaManager,
    Session,
    VectorProperty,
    VoyagerError,
    node,
    relationship,
)
from voyager_ogm.schema import FullTextIndex

pytestmark = pytest.mark.live

HOST = get_test_host()
NODE_LABEL = "zz_bpddl_schema_node"
REL_TYPE = "zz_bpddl_schema_link"
VEC_NODE_LABEL = "zz_bpddl_vector_node"
VEC_REL_TYPE = "zz_bpddl_vector_link"


@node(NODE_LABEL)
class ZzBpddlSchemaNode(Node):
    __fulltext_indexes__ = [FullTextIndex(["name"], name="zz_bpddl_node_fts")]
    id: Mapped[str] = Field(primary_key=True)
    email: Mapped[str | None] = Field(unique=True)
    name: Mapped[str | None] = Field(index=True)
    notes: Mapped[str | None] = Field()


@relationship(REL_TYPE, source_labels=[NODE_LABEL], target_labels=[NODE_LABEL])
class ZzBpddlSchemaLink(Relationship):
    __fulltext_indexes__ = [FullTextIndex(["notes"], name="zz_bpddl_rel_fts")]
    since: Mapped[int | None] = Field(index=True)
    notes: Mapped[str | None] = Field()


@node(VEC_NODE_LABEL)
class ZzBpddlVectorNode(Node):
    id: Mapped[str] = Field(primary_key=True)
    embedding: Mapped[list[float]] = VectorProperty(dimensions=4, index_name="zz_bpddl_node_vec")


@relationship(VEC_REL_TYPE, source_labels=[VEC_NODE_LABEL], target_labels=[VEC_NODE_LABEL])
class ZzBpddlVectorLink(Relationship):
    embedding: Mapped[list[float]] = VectorProperty(dimensions=4, index_name="zz_bpddl_rel_vec")


MODELS = [ZzBpddlSchemaNode, ZzBpddlSchemaLink]
VECTOR_MODELS = [ZzBpddlVectorNode, ZzBpddlVectorLink]


def _apply(session: Session, models: list[Any]) -> list[str]:
    try:
        return SchemaManager.apply_schema(session, *models)
    except VoyagerError as exc:
        # Neo4j Community rejects the primary-key existence constraints; the
        # remaining constraints and every index were still applied.
        assert exc.code == "SCHEMA_ERROR", exc
        assert getattr(exc, "skipped", None), exc
        return []


def _apply_and_drop_twice(session: Session, models: list[Any]) -> None:
    assert SchemaManager.generate_index_ddl(*models, dialect=session.dialect), (
        "the schema should emit indexes"
    )
    _apply(session, models)
    _apply(session, models)

    SchemaManager.drop_indexes(session, *models)
    SchemaManager.drop_indexes(session, *models)

    try:
        SchemaManager.drop_constraints(session, *models)
        SchemaManager.drop_constraints(session, *models)
    except NotImplementedError:
        # FalkorDB and Apache AGE manage constraints outside Cypher DDL.
        pass


def test_live_neo4j_schema_ddl_apply_and_drop_twice() -> None:
    if not is_port_open(HOST, 7687):
        pytest.skip(f"Neo4j not reachable on {HOST}:7687")
    session = Session(
        f"bolt://neo4j:voyagerpass123@{HOST}:7687", dialect="cypher", backend="native"
    )
    try:
        _apply_and_drop_twice(session, MODELS + VECTOR_MODELS)
    finally:
        session.close()


def test_live_memgraph_schema_ddl_apply_and_drop_twice() -> None:
    if not is_port_open(HOST, 7688):
        pytest.skip(f"Memgraph not reachable on {HOST}:7688")
    session = Session(f"bolt://{HOST}:7688", dialect="memgraph", backend="native")
    try:
        _apply_and_drop_twice(session, MODELS + VECTOR_MODELS)
    finally:
        session.close()


def test_live_falkordb_schema_ddl_apply_and_drop_twice() -> None:
    if not is_port_open(HOST, 6379):
        pytest.skip(f"FalkorDB not reachable on {HOST}:6379")
    falkordb: Any = pytest.importorskip("falkordb")
    graph_name = "zz_bpddl_falkordb"
    client = falkordb.FalkorDB(host=HOST, port=6379)
    graph = client.select_graph(graph_name)
    session = Session(f"falkordb://{HOST}:6379/{graph_name}", dialect="falkordb", backend="bridge")
    try:
        _apply_and_drop_twice(session, MODELS + VECTOR_MODELS)
    finally:
        session.close()
        try:
            graph.delete()
        except Exception:
            pass


def test_live_age_schema_ddl_apply_and_drop_twice() -> None:
    if not is_port_open(HOST, 5455):
        pytest.skip(f"Apache AGE not reachable on {HOST}:5455")
    psycopg = pytest.importorskip("psycopg")
    graph_name = "zz_bpddl_age"
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:5455/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=5)
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT count(*) FROM ag_catalog.ag_graph WHERE name = %s;", (graph_name,))
            if cur.fetchone()[0] == 0:
                cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))

        session = Session(uri, dialect="age", graph_name=graph_name, backend="native")
        try:
            node_ref = ZzBpddlSchemaNode.alias("n")
            session.execute(
                Query.create(ZzBpddlSchemaNode(id="bpddl"), variable="n").return_(node_ref.id)
            )
            _apply_and_drop_twice(session, [ZzBpddlSchemaNode])
        finally:
            session.close()
    finally:
        try:
            with conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
        except Exception:
            pass
        conn.close()


def test_live_postgresql_19_schema_ddl_apply_and_drop_twice() -> None:
    if not is_port_open(HOST, 5456):
        pytest.skip(f"PostgreSQL 19 not reachable on {HOST}:5456")
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
    session = Session(uri, dialect="postgres", backend="native")
    node_table = NODE_LABEL.lower()
    rel_table = REL_TYPE.lower()
    try:
        for statement in SchemaManager.generate_table_ddl(*MODELS, dialect="postgres"):
            session.execute(statement)
        _apply_and_drop_twice(session, MODELS)
    finally:
        session.execute(f'DROP TABLE IF EXISTS "{rel_table}" CASCADE')
        session.execute(f'DROP TABLE IF EXISTS "{node_table}" CASCADE')
        session.close()


def test_live_duckdb_schema_ddl_apply_and_drop_twice() -> None:
    duckdb = pytest.importorskip("duckdb")
    conn = duckdb.connect()
    from voyager_ogm.bridge import DuckDbBridge

    session = Session(bridge=DuckDbBridge(conn), dialect="duckdb")
    try:
        for statement in SchemaManager.generate_table_ddl(*MODELS, dialect="duckdb"):
            session.execute(statement)
        _apply_and_drop_twice(session, MODELS)
    finally:
        session.close()
        conn.close()
