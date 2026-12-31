"""Live tests verifying URIs, bridges, SessionContext, MigrationRunner, and introspect_schema per engine."""

from __future__ import annotations

import os
import socket
import uuid
from pathlib import Path

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    MigrationRunner,
    Node,
    Query,
    ReadOnlyViolation,
    Session,
    VoyagerError,
    drift_report,
    introspect_schema,
    node,
)
from voyager_ogm.schema import SchemaManager

HOST = "127.0.0.1"
LIVE_REQUIRED = os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
    "1",
    "true",
    "yes",
}


def _require_port(engine: str, port: int) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return
    except OSError:
        msg = f"{engine} is not reachable on {HOST}:{port}"
        if LIVE_REQUIRED:
            pytest.fail(f"VOYAGER_LIVE_REQUIRED=1: {msg}")
        print(f"[SKIP] {msg}")
        pytest.skip(msg)


def _unique_tag() -> str:
    return uuid.uuid4().hex[:8]


@node("ZzBr732Item")
class ZzBr732Item(Node):
    code: Mapped[str] = Field(unique=True)


@pytest.mark.live
@pytest.mark.parametrize(
    ("engine_name", "port", "uri"),
    [
        ("neo4j_5", 7687, "bolt://neo4j:voyagerpass123@127.0.0.1:7687/neo4j"),
        ("neo4j_2026", 7691, "bolt://neo4j:voyagerpass123@127.0.0.1:7691/neo4j"),
    ],
)
def test_live_neo4j_uri_session_context_migration_and_introspection(
    engine_name: str,
    port: int,
    uri: str,
    tmp_path: Path,
) -> None:
    """Session opened from Neo4j URI carries database/dialect/read_only into MigrationRunner and introspection."""
    _require_port(engine_name, port)
    tag = f"ZzBr732Neo_{_unique_tag()}"

    @node(tag)
    class DynNeoNode(Node):
        code: Mapped[str] = Field()

    rw_sess = Session(uri, backend="bridge", read_only=False)
    ro_sess = Session(uri, backend="bridge", read_only=True, protected=True)
    try:
        assert rw_sess.context.database == "neo4j"
        assert rw_sess.context.dialect in ("cypher", "neo4j")

        create_q = Query.create(DynNeoNode(code="k1"), variable="n").return_("n")
        rw_sess.execute(create_q)

        read_q = Query.match_node("n", labels=[tag]).return_("n")
        rows = ro_sess.execute(read_q).all()
        assert len(rows) == 1

        runner = MigrationRunner(ro_sess, migrations_dir=tmp_path)
        assert runner._database == "neo4j"
        assert runner._read_only is True
        assert runner._protected is True
        with pytest.raises(ReadOnlyViolation):
            MigrationRunner(ro_sess, migrations_dir=tmp_path, read_only=False)

        schema = introspect_schema(ro_sess, sample_size=10)
        assert any(n["name"] == tag for n in schema["nodes"])
        drift = drift_report(ro_sess, [DynNeoNode], label_prefix=tag)
        assert "has_drift" in drift
    finally:
        try:
            del_q = Query.match_node("n", labels=[tag]).detach_delete("n")
            rw_sess.execute(del_q)
        finally:
            ro_sess.close()
            rw_sess.close()


@pytest.mark.live
def test_live_memgraph_uri_session_context_and_introspection(tmp_path: Path) -> None:
    """Session opened from memgraph:// URI carries Memgraph dialect into SessionContext and introspection."""
    _require_port("memgraph", 7688)
    tag = f"ZzBr732Mg_{_unique_tag()}"

    @node(tag)
    class DynMgNode(Node):
        code: Mapped[str] = Field()

    uri = "memgraph://127.0.0.1:7688"
    rw_sess = Session(uri, backend="bridge")
    ro_sess = Session(uri, dialect="memgraph", backend="bridge", read_only=True, protected=True)
    try:
        assert rw_sess.context.dialect == "cypher"
        assert rw_sess._bridge.engine == "memgraph"
        rw_sess.execute(Query.create(DynMgNode(code="m1"), variable="n").return_("n"))
        assert len(ro_sess.execute(Query.match_node("n", labels=[tag]).return_("n")).all()) == 1

        runner = MigrationRunner(ro_sess, migrations_dir=tmp_path)
        assert runner._dialect == "memgraph"
        assert runner._read_only is True
        schema = introspect_schema(ro_sess, sample_size=10)
        assert any(n["name"] == tag for n in schema["nodes"])
    finally:
        try:
            rw_sess.execute(Query.match_node("n", labels=[tag]).detach_delete("n"))
        finally:
            ro_sess.close()
            rw_sess.close()


@pytest.mark.live
def test_live_falkordb_uri_session_context_and_introspection(tmp_path: Path) -> None:
    """Session opened from falkor:// URI preserves graph name across SessionContext, MigrationRunner, and introspection."""
    _require_port("falkordb", 6379)
    graph = f"zz_br732_fg_{_unique_tag()}"
    uri = f"falkor://127.0.0.1:6379?graph={graph}"

    @node("ZzBr732FkNode")
    class DynFkNode(Node):
        code: Mapped[str] = Field()

    rw_sess = Session(uri, backend="bridge")
    ro_sess = Session(uri, backend="bridge", read_only=True, protected=True)
    try:
        assert rw_sess.context.dialect == "falkordb"
        assert rw_sess.context.graph_name == graph

        rw_sess.execute(Query.create(DynFkNode(code="f1"), variable="n").return_("n"))
        assert (
            len(ro_sess.execute(Query.match_node("n", labels=["ZzBr732FkNode"]).return_("n")).all())
            == 1
        )

        # Read-only bridge routes compiled mutation via GRAPH.RO_QUERY which server rejects
        with pytest.raises(VoyagerError):
            ro_sess.execute(Query.create(DynFkNode(code="f2"), variable="n").return_("n"))

        runner = MigrationRunner(ro_sess, migrations_dir=tmp_path)
        assert runner._graph_name == graph
        assert runner._dialect == "falkordb"

        schema = introspect_schema(ro_sess, sample_size=10)
        assert any(n["name"] == "ZzBr732FkNode" for n in schema["nodes"])
    finally:
        try:
            rw_sess._bridge.graph.delete()
        except Exception:
            pass
        ro_sess.close()
        rw_sess.close()


@pytest.mark.live
def test_live_age_uri_session_context_and_migration_runner(tmp_path: Path) -> None:
    """Session opened from postgresql://...?dialect=age&graph=... carries graph_name and age dialect."""
    _require_port("apache_age", 5455)
    graph = f"zz_br732_age_{_unique_tag()}"
    uri = f"postgresql://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph?dialect=age&graph={graph}"

    @node("ZzBr732AgeNode")
    class DynAgeNode(Node):
        code: Mapped[str] = Field()

    graph_created = False
    sess = Session(uri, backend="bridge", protected=True)
    try:
        assert sess.context.dialect == "age"
        assert sess.context.database == "voyager_graph"
        assert sess.context.graph_name == graph

        sess.execute(f"SELECT * FROM ag_catalog.create_graph('{graph}');")
        graph_created = True
        sess.execute(Query.create(DynAgeNode(code="a1"), variable="n").return_("n"))
        assert (
            len(sess.execute(Query.match_node("n", labels=["ZzBr732AgeNode"]).return_("n")).all())
            == 1
        )

        runner = MigrationRunner(sess, migrations_dir=tmp_path)
        assert runner._graph_name == graph
        assert runner._database == "voyager_graph"
        assert runner._dialect == "age"

        # Native AGE introspection reports UNSUPPORTED_FEATURE cleanly via SessionContext URI
        with pytest.raises(VoyagerError) as intro_exc:
            introspect_schema(sess)
        assert intro_exc.value.code == "UNSUPPORTED_FEATURE"
    finally:
        try:
            if graph_created:
                import psycopg

                with psycopg.connect(
                    "postgresql://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph",
                    autocommit=True,
                ) as cleanup_conn:
                    cleanup_conn.execute("LOAD 'age';")
                    cleanup_conn.execute('SET search_path = ag_catalog, "$user", public;')
                    cleanup_conn.execute("SELECT * FROM ag_catalog.drop_graph(%s, true);", (graph,))
        finally:
            sess.close()


@pytest.mark.live
def test_live_postgres_pgq_uri_session_context_and_introspection(tmp_path: Path) -> None:
    """Session opened from PG19 ?graph= URI carries graph_name into SchemaManager, MigrationRunner, and introspection."""
    _require_port("pg19_sql_pgq", 5456)
    suffix = _unique_tag()
    table = f"zz_br732_pgq_tbl_{suffix}"
    graph = f"zz_br732_pgq_{suffix}"
    uri = f"postgresql://postgres:voyagerpass123@127.0.0.1:5456/voyager_graph?graph={graph}"

    @node(table)
    class DynPgqNode(Node):
        id: Mapped[int] = Field(primary_key=True)
        code: Mapped[str] = Field()

    sess = Session(uri, backend="bridge", read_only=False)
    ro_sess = Session(uri, backend="bridge", read_only=True, protected=True)
    try:
        assert sess.context.dialect == "sql_pgq"
        assert sess.context.database == "voyager_graph"
        assert sess.context.graph_name == graph

        for ddl_stmt in SchemaManager.generate_table_ddl(DynPgqNode):
            sess.execute(ddl_stmt)
        sess.execute(f"INSERT INTO {table} (id, code) VALUES (1, 'pgq1')")
        SchemaManager.create_property_graph(sess, graph, DynPgqNode)

        q = Query.match(DynPgqNode).return_(DynPgqNode.code)
        assert (
            ro_sess.execute(q).all() == [{"n_code": "pgq1"}] or len(ro_sess.execute(q).all()) == 1
        )

        runner = MigrationRunner(ro_sess, migrations_dir=tmp_path)
        assert runner._graph_name == graph
        assert runner._database == "voyager_graph"

        schema = introspect_schema(ro_sess, sample_size=10)
        assert any(n["name"] == table for n in schema["nodes"])
    finally:
        try:
            sess.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph}")
        except Exception:
            pass
        try:
            sess.execute(f"DROP TABLE IF EXISTS {table}")
        except Exception:
            pass
        ro_sess.close()
        sess.close()


@pytest.mark.live
def test_live_duckdb_and_relate_uri_session_context(tmp_path: Path) -> None:
    """Embedded duckdb:// and relate:// URIs flow through SessionContext to MigrationRunner and introspection."""
    duck_file = tmp_path / "zz_br732.duckdb"
    duck_uri = f"duckdb://{duck_file}?graph=zz_br732_dg"
    duck_sess = Session(duck_uri, backend="bridge")
    try:
        assert duck_sess.context.dialect == "duck_pgq"
        assert duck_sess.context.graph_name == "zz_br732_dg"
        assert duck_sess.context.database == str(duck_file)
        runner = MigrationRunner(duck_sess, migrations_dir=tmp_path)
        assert runner._graph_name == "zz_br732_dg"
        with pytest.raises(VoyagerError) as intro_exc:
            introspect_schema(duck_sess)
        assert intro_exc.value.code == "UNSUPPORTED_FEATURE"
    finally:
        duck_sess.close()

    @node("ZzBr732RelNode")
    class DynRelNode(Node):
        code: Mapped[str] = Field()

    relate_sess = Session("relate://:memory:?graph=zz_br732_rg", backend="bridge")
    try:
        assert relate_sess.context.dialect in ("cypher", "relate")
        assert relate_sess.context.graph_name == "zz_br732_rg"
        relate_sess.execute(Query.create(DynRelNode(code="r1"), variable="n").return_("n"))
        assert (
            len(
                relate_sess.execute(
                    Query.match_node("n", labels=["ZzBr732RelNode"]).return_("n")
                ).all()
            )
            == 1
        )
    finally:
        relate_sess.close()


@pytest.mark.live
@pytest.mark.asyncio
async def test_live_async_session_context_neo4j() -> None:
    """AsyncSession carries SessionContext from URI on live Bolt endpoint."""
    _require_port("neo4j_5", 7687)
    tag = f"ZzBr732AsyncNeo_{_unique_tag()}"
    uri = "bolt://neo4j:voyagerpass123@127.0.0.1:7687/neo4j"
    async_sess = AsyncSession(uri, backend="bridge", read_only=True, protected=True)
    try:
        assert async_sess.context.database == "neo4j"
        assert async_sess.context.read_only is True
        assert async_sess.context.protected is True
        rows = (await async_sess.execute(Query.match_node("n", labels=[tag]).return_("n"))).all()
        assert rows == []
    finally:
        await async_sess.close()


@pytest.mark.live
def test_live_falkordb_logical_database_bridge_write_native_read_and_db0_isolation(
    tmp_path: Path,
) -> None:
    """Write via bridge at /3?graph=..., read natively with same URI, confirm absent in db 0, and clean up db 3."""
    _require_port("falkordb", 6379)
    from falkordb import FalkorDB

    graph = f"zz_br732b_fk_db3_{_unique_tag()}"
    uri_db3 = f"redis://127.0.0.1:6379/3?graph={graph}"

    @node("ZzBr732bDb3Node")
    class DynDb3Node(Node):
        code: Mapped[str] = Field()

    bridge_sess = Session(uri_db3, backend="bridge")
    native_sess = Session(uri_db3, backend="native")
    db0_client = FalkorDB.from_url("redis://127.0.0.1:6379", db=0)
    db3_client = FalkorDB.from_url("redis://127.0.0.1:6379", db=3)
    try:
        bridge_sess.execute(Query.create(DynDb3Node(code="db3_v1"), variable="n").return_("n"))

        rows = native_sess.execute(Query.match(DynDb3Node).return_(DynDb3Node.code)).all()
        assert len(rows) == 1
        assert list(rows[0].values()) == ["db3_v1"]

        db0_graphs = db0_client.list_graphs()
        assert graph not in db0_graphs
        db3_graphs = db3_client.list_graphs()
        assert graph in db3_graphs

        introspected = introspect_schema(bridge_sess, sample_size=10)
        assert any(n["name"] == "ZzBr732bDb3Node" for n in introspected["nodes"])

        drift = drift_report(bridge_sess, [DynDb3Node])
        assert drift["has_drift"] is False

        runner = MigrationRunner(bridge_sess, migrations_dir=tmp_path)
        assert runner.status()["applied"] == []
        assert graph not in db0_client.list_graphs()
    finally:
        try:
            db3_client.select_graph(graph).delete()
        except Exception:
            pass
        bridge_sess.close()
        native_sess.close()
        try:
            db0_client.connection_pool.disconnect()
        except Exception:
            pass
        try:
            db3_client.connection_pool.disconnect()
        except Exception:
            pass


@pytest.mark.live
def test_live_postgres_omitted_port_uses_pgport_and_query_params(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """PostgreSQL URI without explicit port respects PGPORT and strips native-only params."""
    _require_port("pg19_sql_pgq", 5456)
    monkeypatch.setenv("PGPORT", "5456")
    uri = (
        "postgresql://postgres:voyagerpass123@127.0.0.1/voyager_graph"
        "?query_timeout=15&prepared_statement_cache_size=0&ssl=false"
    )
    sess = Session(uri, backend="bridge")
    try:
        assert sess.context.dialect == "sql_pgq"
        assert sess.context.database == "voyager_graph"
        assert sess.bridge.query_timeout == 15.0
        assert sess.bridge.conn.info.port == 5456
        rows = sess.execute("SHOW server_version").all()
        assert rows and str(rows[0]["server_version"]).startswith("19")
    finally:
        sess.close()
