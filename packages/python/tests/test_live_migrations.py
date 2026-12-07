"""Live schema migration and drift tests across supported engines (#120, #266)."""

from __future__ import annotations

import json
import os
import socket
import uuid
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
from conftest import get_test_host
from voyager_ogm import (
    Field,
    Mapped,
    MigrationRunner,
    Migrator,
    NativeClient,
    Node,
    Session,
    VoyagerError,
    drift_report,
    introspect_schema,
    node,
)
from voyager_ogm._voyager_rs import migrate_acquire_lock, migrate_release_lock

pytestmark = pytest.mark.live

HOST = get_test_host()


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=2.0):
            return True
    except OSError:
        return False


def _live_required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in ("1", "true", "yes")


def _require_reachable(engine: str, port: int, *, required: bool | None = None) -> None:
    if _reachable(port):
        return
    msg = f"{engine} is not reachable on {HOST}:{port}"
    is_req = _live_required() if required is None else required
    if is_req:
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set, refusing to skip: {msg}")
    pytest.skip(msg)


def _write_revision(root: Path, payload: dict[str, Any]) -> None:
    path = root / f"{payload['id']}.json"
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def _cleanup_graph_prefix(client: NativeClient, rev_prefix: str, labels: tuple[str, ...]) -> None:
    for label in labels:
        try:
            client.execute_sync(f"MATCH (n:{label}) DETACH DELETE n")
        except Exception:
            pass
    try:
        client.execute_sync(
            "MATCH (m:__VoyagerMigration) WHERE m.id STARTS WITH $p DELETE m",
            {"p": rev_prefix},
        )
    except Exception:
        pass
    try:
        client.execute_sync(
            "MATCH (p:__VoyagerMigrationProgress) WHERE p.revision_id STARTS WITH $p DELETE p",
            {"p": rev_prefix},
        )
    except Exception:
        pass
    try:
        client.execute_sync("MATCH (l:__VoyagerMigrationLock) DELETE l")
    except Exception:
        pass


def _cleanup_neo4j_ddl(client: NativeClient, labels: tuple[str, ...]) -> None:
    try:
        rows = client.execute_sync(
            "SHOW CONSTRAINTS YIELD name, labelsOrTypes RETURN name, labelsOrTypes"
        ).to_dicts()
        for row in rows:
            owners = row.get("labelsOrTypes") or []
            if any(o in labels or o == "__VoyagerMigrationLock" for o in owners):
                client.execute_sync(f"DROP CONSTRAINT {row['name']} IF EXISTS")
    except Exception:
        pass
    try:
        rows = client.execute_sync(
            "SHOW INDEXES YIELD name, labelsOrTypes, owningConstraint RETURN name, labelsOrTypes, owningConstraint"
        ).to_dicts()
        for row in rows:
            if row.get("owningConstraint") is not None:
                continue
            owners = row.get("labelsOrTypes") or []
            if any(o in labels for o in owners):
                client.execute_sync(f"DROP INDEX {row['name']} IF EXISTS")
    except Exception:
        pass


def _cleanup_memgraph_ddl(client: NativeClient, labels: tuple[str, ...]) -> None:
    try:
        rows = client.execute_sync("SHOW CONSTRAINT INFO").to_dicts()
        for row in rows:
            lbl = row.get("label")
            if lbl not in labels and lbl != "__VoyagerMigrationLock":
                continue
            ctype = row.get("constraint type")
            props = row.get("properties")
            if ctype == "unique" and isinstance(props, list) and props:
                prop_expr = ", ".join(f"n.{p}" for p in props)
                client.execute_sync(f"DROP CONSTRAINT ON (n:{lbl}) ASSERT ({prop_expr}) IS UNIQUE")
            elif ctype == "exists" and isinstance(props, str):
                client.execute_sync(f"DROP CONSTRAINT ON (n:{lbl}) ASSERT EXISTS (n.{props})")
    except Exception:
        pass
    try:
        rows = client.execute_sync("SHOW INDEX INFO").to_dicts()
        for row in rows:
            lbl = row.get("label")
            prop = row.get("property")
            if lbl in labels and prop:
                client.execute_sync(f"DROP INDEX ON :{lbl}({prop})")
    except Exception:
        pass


@pytest.fixture
def neo4j_env() -> Iterator[tuple[NativeClient, str, str]]:
    _require_reachable("Neo4j", 7687)
    uri = f"bolt://neo4j:voyagerpass123@{HOST}:7687"
    client = NativeClient(uri, min_idle=1, max_size=2)
    tag = f"ZzMig120Py{os.getpid()}"
    rev_prefix = f"zz_mig120_py_{os.getpid()}_"
    _cleanup_graph_prefix(client, rev_prefix, (f"{tag}User", f"{tag}Tag"))
    _cleanup_neo4j_ddl(client, (f"{tag}User", f"{tag}Tag"))
    yield client, uri, tag
    _cleanup_neo4j_ddl(client, (f"{tag}User", f"{tag}Tag"))
    _cleanup_graph_prefix(client, rev_prefix, (f"{tag}User", f"{tag}Tag"))
    client.close()


def test_live_neo4j_migrations_guardrails_lock_and_drift(
    neo4j_env: tuple[NativeClient, str, str], tmp_path: Path
) -> None:
    client, uri, tag = neo4j_env
    user_label = f"{tag}User"
    rev_prefix = f"zz_mig120_py_{os.getpid()}_"

    @node(user_label)
    class PyUser(Node):
        uid: Mapped[str] = Field(primary_key=True)
        email: Mapped[str | None] = Field(unique=True)
        name: Mapped[str | None] = Field(index=True)

    @node(user_label)
    class PyUserDrifted(Node):
        uid: Mapped[str] = Field(primary_key=True)
        email: Mapped[str | None] = Field(unique=True)
        bio: Mapped[str | None] = Field(index=True)

    r1 = f"{rev_prefix}0001_user"
    r2 = f"{rev_prefix}0002_name_idx"
    _write_revision(
        tmp_path,
        {
            "schema_version": 1,
            "id": r1,
            "parent": None,
            "description": "Create PyUser label constraints",
            "upgrade": [
                {
                    "kind": "create_node",
                    "name": user_label,
                    "labels": [user_label],
                    "properties": {
                        "uid": {"type": "STRING", "unique": True},
                        "email": {"type": "STRING", "unique": True},
                    },
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_node",
                    "name": user_label,
                    "labels": [user_label],
                    "properties": {
                        "uid": {"type": "STRING", "unique": True},
                        "email": {"type": "STRING", "unique": True},
                    },
                }
            ],
        },
    )
    _write_revision(
        tmp_path,
        {
            "schema_version": 1,
            "id": r2,
            "parent": r1,
            "description": "Add name index",
            "upgrade": [
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [user_label],
                    "properties": ["name"],
                    "index_type": "BTREE",
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_index",
                    "entity": "node",
                    "labels_or_types": [user_label],
                    "properties": ["name"],
                    "index_type": "BTREE",
                }
            ],
        },
    )

    runner = MigrationRunner(uri, tmp_path)
    # 1. Dry run must not mutate DB.
    dry = runner.upgrade(dry_run=True)
    assert dry["dry_run"] is True
    assert [rev["id"] for rev in dry["plan"]["revisions"]] == [r1, r2]
    assert runner.status()["current_revision"] is None

    # 2. read_only refuses pending changes, but a dry run still previews them.
    dry_ro = runner.upgrade(dry_run=True, read_only=True)
    assert dry_ro["dry_run"] is True
    assert [rev["id"] for rev in dry_ro["plan"]["revisions"]] == [r1, r2]
    with pytest.raises(VoyagerError) as exc_ro:
        runner.upgrade(read_only=True)
    assert exc_ro.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    # 3. Wrong plan_hash refused; exact plan_hash succeeds.
    with pytest.raises(VoyagerError) as exc_hash:
        runner.upgrade(plan_hash="sha256:0000")
    assert exc_hash.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    applied = runner.upgrade(plan_hash=dry["plan"]["plan_hash"])
    assert applied["applied_revisions"] == [r1, r2]
    assert applied["current_revision"] == r2

    # 4. Re-running upgrade is a no-op.
    noop = runner.upgrade()
    assert noop["applied_revisions"] == []
    assert noop["executed_statements"] == 0

    # 5. Introspection & drift hide __VoyagerMigration bookkeeping.
    live = introspect_schema(uri)
    node_names = {n["name"] for n in live["nodes"]}
    assert "__VoyagerMigration" not in node_names
    assert "__VoyagerMigrationLock" not in node_names
    assert "__VoyagerMigrationProgress" not in node_names

    client.execute_sync(f"CREATE (u:{user_label} {{uid: 'u1', email: 'a@b.c', name: 'Alice'}})")
    clean_drift = runner.drift([PyUser], label_prefix=tag)
    assert clean_drift["has_drift"] is False, clean_drift

    drifted = drift_report(uri, [PyUserDrifted], label_prefix=tag)
    assert drifted["has_drift"] is True
    assert drifted["missing_indexes"], drifted
    assert drifted["extra_indexes"], drifted

    # 6. Lock contention blocks a second concurrent runner.
    ext_owner = f"py-lock-{uuid.uuid4().hex[:8]}"
    migrate_acquire_lock(uri, ext_owner, 60)
    try:
        with pytest.raises(VoyagerError) as exc_lock:
            runner.downgrade()
        assert exc_lock.value.code == "MIGRATION_LOCKED"
    finally:
        migrate_release_lock(uri, ext_owner)

    # 7. Protected blocks destructive downgrade; allow_destructive executes it.
    with pytest.raises(VoyagerError) as exc_prot:
        runner.downgrade(to="base", protected=True)
    assert exc_prot.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    down = runner.downgrade(to="base", protected=True, allow_destructive=True)
    assert down["applied_revisions"] == [r2, r1]
    assert down["current_revision"] is None


def test_live_memgraph_migrations_and_drift(tmp_path: Path) -> None:
    _require_reachable("Memgraph", 7688)
    uri = f"bolt://{HOST}:7688"
    client = NativeClient(uri, min_idle=1, max_size=2)
    tag = f"ZzMig120MgPy{os.getpid()}"
    rev_prefix = f"zz_mig120_mg_py_{os.getpid()}_"
    _cleanup_graph_prefix(client, rev_prefix, (tag,))
    _cleanup_memgraph_ddl(client, (tag,))

    try:

        @node(tag)
        class MgUser(Node):
            uid: Mapped[str] = Field(primary_key=True)
            name: Mapped[str | None] = Field(index=True)

        @node(tag)
        class MgUserAlt(Node):
            uid: Mapped[str] = Field(primary_key=True)
            bio: Mapped[str | None] = Field(unique=True)

        r1 = f"{rev_prefix}0001_user"
        _write_revision(
            tmp_path,
            {
                "schema_version": 1,
                "id": r1,
                "parent": None,
                "upgrade": [
                    {
                        "kind": "create_node",
                        "name": tag,
                        "labels": [tag],
                        "properties": {
                            "uid": {"type": "STRING", "primary_key": True},
                            "name": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
                "downgrade": [
                    {
                        "kind": "drop_node",
                        "name": tag,
                        "labels": [tag],
                        "properties": {
                            "uid": {"type": "STRING", "primary_key": True},
                            "name": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
            },
        )
        runner = MigrationRunner(uri, tmp_path)
        res = runner.upgrade()
        assert res["applied_revisions"] == [r1]
        assert runner.upgrade()["executed_statements"] == 0

        client.execute_sync(f"CREATE (n:{tag} {{uid: '1', name: 'A'}})")
        assert runner.drift([MgUser], label_prefix=tag)["has_drift"] is False
        d = runner.drift([MgUserAlt], label_prefix=tag)
        assert d["has_drift"] is True
        assert d["missing_constraints"]

        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
    finally:
        _cleanup_memgraph_ddl(client, (tag,))
        _cleanup_graph_prefix(client, rev_prefix, (tag,))
        client.close()


def test_live_falkordb_migrations_and_drift(tmp_path: Path) -> None:
    _require_reachable("FalkorDB", 6379)
    try:
        import falkordb as falkordb_pkg
    except ImportError:
        if _live_required():
            pytest.fail("VOYAGER_LIVE_REQUIRED is set, but optional 'falkordb' package is missing")
        pytest.skip("optional 'falkordb' package is not installed")
    graph_name = f"zz_mig120_py_fk_{os.getpid()}"
    uri = f"falkordb://{HOST}:6379?graph={graph_name}"
    db = falkordb_pkg.FalkorDB(host=HOST, port=6379)
    try:
        db.select_graph(graph_name).delete()
    except Exception:
        pass

    tag = f"ZzMig120FkPy{os.getpid()}"

    @node(tag)
    class FkItem(Node):
        sku: Mapped[str] = Field(primary_key=True)
        title: Mapped[str | None] = Field(index=True)

    @node(tag)
    class FkItemDrift(Node):
        sku: Mapped[str] = Field(primary_key=True)
        code: Mapped[str | None] = Field(index=True)

    try:
        _write_revision(
            tmp_path,
            {
                "schema_version": 1,
                "id": "0001_item",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "create_node",
                        "name": tag,
                        "labels": [tag],
                        "properties": {
                            "sku": {"type": "STRING", "primary_key": True},
                            "title": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
                "downgrade": [
                    {
                        "kind": "drop_node",
                        "name": tag,
                        "labels": [tag],
                        "properties": {
                            "sku": {"type": "STRING", "primary_key": True},
                            "title": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
            },
        )
        runner = MigrationRunner(uri, tmp_path)
        res = runner.upgrade()
        assert res["applied_revisions"] == ["0001_item"]
        assert runner.upgrade()["executed_statements"] == 0

        db.select_graph(graph_name).query(f"CREATE (:{tag} {{sku: 's1', title: 'Widget'}})")
        assert runner.drift([FkItem], label_prefix=tag)["has_drift"] is False
        drifted = runner.drift([FkItemDrift], label_prefix=tag)
        assert drifted["has_drift"] is True
        assert drifted["missing_indexes"]
        assert drifted["extra_indexes"]

        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
    finally:
        try:
            db.select_graph(graph_name).delete()
        except Exception:
            pass


def test_live_postgres19_sql_pgq_migrations_and_drift(tmp_path: Path) -> None:
    _require_reachable("PostgreSQL 19", 5456)
    base = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
    graph_name = f"zz_mig120_py_pgq_{os.getpid()}"
    table = f"zz_mig120_py_acct_{os.getpid()}"
    uri = f"{base}?graph={graph_name}"
    client = NativeClient(base, min_idle=1, max_size=2)

    @node(table)
    class PgAccount(Node):
        id: Mapped[str] = Field(primary_key=True)
        email: Mapped[str | None] = Field(index=True)

    @node(table)
    class PgAccountDrifted(Node):
        id: Mapped[str] = Field(primary_key=True)
        email: Mapped[str | None] = Field(unique=True)

    def _drop_all() -> None:
        for stmt in (
            f"DROP PROPERTY GRAPH IF EXISTS {graph_name} CASCADE",
            f'DROP TABLE IF EXISTS "{table}" CASCADE',
            'DROP TABLE IF EXISTS "__voyager_migrations" CASCADE',
            'DROP TABLE IF EXISTS "__voyager_migration_lock" CASCADE',
            'DROP TABLE IF EXISTS "__voyager_migration_progress" CASCADE',
        ):
            try:
                client.execute_sync(stmt)
            except Exception:
                pass

    _drop_all()
    try:
        _write_revision(
            tmp_path,
            {
                "schema_version": 1,
                "id": "0001_acct",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "create_node",
                        "name": table,
                        "labels": [table],
                        "primary_key": "id",
                        "properties": {
                            "id": {"type": "STRING", "primary_key": True},
                            "email": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
                "downgrade": [
                    {
                        "kind": "drop_node",
                        "name": table,
                        "labels": [table],
                        "primary_key": "id",
                        "properties": {
                            "id": {"type": "STRING", "primary_key": True},
                            "email": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
            },
        )
        runner = MigrationRunner(uri, tmp_path)
        res = runner.upgrade()
        assert res["applied_revisions"] == ["0001_acct"]
        assert runner.upgrade()["executed_statements"] == 0

        clean = runner.drift([PgAccount], label_prefix=table)
        assert clean["has_drift"] is False, json.dumps(clean, indent=2)
        drifted = runner.drift([PgAccountDrifted], label_prefix=table)
        assert drifted["has_drift"] is True
        assert drifted["missing_constraints"]

        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
    finally:
        _drop_all()
        client.close()


def test_live_age_raw_sql_migration_and_unsupported_drift(tmp_path: Path) -> None:
    _require_reachable("Apache AGE", 5455)
    uri = f"age://postgres:voyagerpass123@{HOST}:5455/voyager_graph"
    table = f"zz_mig120_py_age_audit_{os.getpid()}"
    client = NativeClient(
        f"postgresql://postgres:voyagerpass123@{HOST}:5455/voyager_graph",
        min_idle=1,
        max_size=2,
    )

    def _drop_all() -> None:
        for stmt in (
            f'DROP TABLE IF EXISTS public."{table}" CASCADE',
            'DROP TABLE IF EXISTS public."__voyager_migrations" CASCADE',
            'DROP TABLE IF EXISTS public."__voyager_migration_lock" CASCADE',
            'DROP TABLE IF EXISTS public."__voyager_migration_progress" CASCADE',
        ):
            try:
                client.execute_sync(stmt)
            except Exception:
                pass

    _drop_all()
    try:
        _write_revision(
            tmp_path,
            {
                "schema_version": 1,
                "id": "0001_age_audit",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "age",
                        "statement": f'CREATE TABLE IF NOT EXISTS public."{table}" (id TEXT PRIMARY KEY);',
                    }
                ],
                "downgrade": [
                    {
                        "kind": "raw",
                        "dialect": "age",
                        "statement": f'DROP TABLE IF EXISTS public."{table}";',
                    }
                ],
            },
        )
        runner = MigrationRunner(uri, tmp_path)
        res = runner.upgrade()
        assert res["applied_revisions"] == ["0001_age_audit"]
        assert runner.upgrade()["executed_statements"] == 0

        # AGE live introspection / drift returns coded UNSUPPORTED_FEATURE.
        with pytest.raises(VoyagerError) as exc_drift:
            runner.drift([])
        assert exc_drift.value.code == "UNSUPPORTED_FEATURE"

        down = runner.downgrade(to="base")
        assert down["current_revision"] is None
    finally:
        _drop_all()
        client.close()


def test_live_neo4j_project_config_guardrails_and_session_from_profile(
    neo4j_env: tuple[NativeClient, str, str],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _, cleanup_uri, tag = neo4j_env
    user_label = f"{tag}Cfg492User"
    rev_id = f"zz_cfg492_py_{os.getpid()}_0001_init"

    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)
    monkeypatch.setenv("VOYAGER_ZZ_CFG492_NEO4J_PASSWORD", "voyagerpass123")

    mig_dir = tmp_path / "db_migrations"
    mig_dir.mkdir()
    _write_revision(
        mig_dir,
        {
            "schema_version": 1,
            "id": rev_id,
            "parent": None,
            "upgrade": [
                {
                    "kind": "create_node",
                    "name": user_label,
                    "labels": [user_label],
                    "properties": {"uid": {"type": "STRING", "unique": True}},
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_node",
                    "name": user_label,
                    "labels": [user_label],
                    "properties": {"uid": {"type": "STRING", "unique": True}},
                }
            ],
        },
    )

    bolt_uri = f"bolt://{HOST}:7687"
    (tmp_path / "voyager.toml").write_text(
        f'[migrations]\ndirectory = "db_migrations"\nsum_file = "db_migrations/custom.sum"\n\n'
        f'[profiles.ro]\nuri = "{bolt_uri}"\nusername = "neo4j"\npassword_env = "VOYAGER_ZZ_CFG492_NEO4J_PASSWORD"\nread_only = true\n\n'
        f'[profiles.prod]\nuri = "{bolt_uri}"\nusername = "neo4j"\npassword_env = "VOYAGER_ZZ_CFG492_NEO4J_PASSWORD"\nprotected = true\nallow_destructive = false\n',
        encoding="utf-8",
    )

    client = NativeClient(cleanup_uri, min_idle=1, max_size=2)
    try:
        ro_runner = Migrator.from_project(tmp_path, profile="ro")
        with pytest.raises(VoyagerError) as exc_ro:
            ro_runner.upgrade()
        assert exc_ro.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

        prod_runner = Migrator.from_project(tmp_path, profile="prod")
        up = prod_runner.upgrade()
        assert up["applied_revisions"] == [rev_id]

        with Session.from_profile("prod", path=tmp_path) as sess:
            rows = sess.execute("RETURN 492 AS cfg_id").all()
            assert rows == [{"cfg_id": 492}]

        with pytest.raises(VoyagerError) as exc_prot:
            prod_runner.downgrade(to="base")
        assert exc_prot.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

        down = prod_runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
    finally:
        _cleanup_neo4j_ddl(client, (user_label,))
        _cleanup_graph_prefix(client, f"zz_cfg492_py_{os.getpid()}_", (user_label,))
        client.close()


def test_live_neo4j_stale_progress_resume_refusal_and_lease_renewal(
    neo4j_env: tuple[NativeClient, str, str],
    tmp_path: Path,
) -> None:
    import concurrent.futures
    import time

    client, uri, tag = neo4j_env
    lbl = f"{tag}Fix120Py"
    gate_lbl = f"{tag}Fix120PyGate"
    r1 = f"zz_fix120_py_{os.getpid()}_0001_init"
    r2 = f"zz_fix120_py_{os.getpid()}_0002_gate"
    r3 = f"zz_fix120_py_{os.getpid()}_0003_slow"

    try:
        client.execute_sync(f"MATCH (n:{gate_lbl}) DETACH DELETE n")
        rev1 = {
            "schema_version": 1,
            "id": r1,
            "parent": None,
            "upgrade": [
                {
                    "kind": "create_node",
                    "name": lbl,
                    "labels": [lbl],
                    "properties": {"uid": {"type": "STRING", "unique": True}},
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_node",
                    "name": lbl,
                    "labels": [lbl],
                    "properties": {"uid": {"type": "STRING", "unique": True}},
                }
            ],
        }
        rev2_orig = {
            "schema_version": 1,
            "id": r2,
            "parent": r1,
            "upgrade": [
                {
                    "kind": "raw",
                    "dialect": "cypher",
                    "statement": f"MATCH (g:{gate_lbl} {{ok: true}}) WITH count(g) AS c RETURN 1 / c AS n",
                }
            ],
            "downgrade": [{"kind": "raw", "dialect": "cypher", "statement": "RETURN 1 AS down_ok"}],
        }
        _write_revision(tmp_path, rev1)
        _write_revision(tmp_path, rev2_orig)

        runner = MigrationRunner(uri, tmp_path, lock_ttl_seconds=2)
        runner.upgrade(to=r1)

        # Inject stale progress for already-applied r1 (#4) and run upgrade hitting r2 failure.
        client.execute_sync(
            f"MERGE (p:__VoyagerMigrationProgress {{revision_id: '{r1}'}}) "
            "SET p.direction = 'upgrade', p.plan_hash = 'stale', p.completed_steps = 1, "
            "p.total_steps = 1, p.status = 'in_progress', p.updated_at_ms = 1000"
        )
        with pytest.raises(VoyagerError):
            runner.upgrade()

        # Stale r1 progress was cleared while r2 failed progress remains; editing r2 refuses resume (#2).
        rev2_edited = dict(rev2_orig)
        rev2_edited["upgrade"] = [{"kind": "raw", "dialect": "cypher", "statement": "RETURN 1"}]
        _write_revision(tmp_path, rev2_edited)
        with pytest.raises(VoyagerError) as exc_chk:
            runner.upgrade(resume=True)
        assert exc_chk.value.code == "MIGRATION_CHECKSUM_MISMATCH"

        # Restore r2, create gate node, add slow r3, and verify lease renewal across 2s TTL (#3).
        _write_revision(tmp_path, rev2_orig)
        client.execute_sync(f"CREATE (:{gate_lbl} {{ok: true}})")
        resumed = runner.upgrade(resume=True)
        assert resumed["applied_revisions"] == [r2]

        _write_revision(
            tmp_path,
            {
                "schema_version": 1,
                "id": r3,
                "parent": r2,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "cypher",
                        "statement": f"MATCH (g:{gate_lbl}) SET g.done = true RETURN count(g) AS n",
                    }
                ],
                "downgrade": [
                    {"kind": "raw", "dialect": "cypher", "statement": "RETURN 1 AS down_ok"}
                ],
            },
        )
        # Hold a write lock on gate_lbl so r3 deterministically blocks while lease renews across 2s TTL (F21).
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            with Session(uri) as lock_sess, lock_sess.transaction():
                lock_sess.execute(f"MATCH (g:{gate_lbl}) SET g.hold = 1")
                fut = pool.submit(runner.upgrade)
                deadline = time.monotonic() + 30.0
                lock_expires: list[int] = []
                first_seen_at: float | None = None
                while time.monotonic() < deadline:
                    rows = client.execute_sync(
                        "MATCH (l:__VoyagerMigrationLock {lock_id: 'default'}) RETURN l.expires_at_ms AS exp"
                    ).records
                    if rows:
                        exp = int(rows[0]["exp"])
                        if first_seen_at is None:
                            first_seen_at = time.monotonic()
                        if not lock_expires or exp > lock_expires[-1]:
                            lock_expires.append(exp)
                        if (
                            len(lock_expires) >= 2
                            and first_seen_at is not None
                            and (time.monotonic() - first_seen_at) >= 4.5
                        ):
                            break
                    time.sleep(0.35)
                assert not fut.done(), (
                    "gated migration step must stay blocked while gate tx is open"
                )
                assert len(lock_expires) >= 2 and lock_expires[-1] > lock_expires[0], (
                    f"expected lock lease renewal timestamps to advance, got {lock_expires!r}"
                )
                with pytest.raises(VoyagerError) as exc_lock:
                    migrate_acquire_lock(uri, "py-late-intruder", 10)
                assert exc_lock.value.code == "MIGRATION_LOCKED"
            # Inner `with` exited -> Neo4j write lock released -> worker completes r3.
            slow_res = fut.result(timeout=30)
        assert slow_res["applied_revisions"] == [r3]
        assert slow_res["revision_durations"]

        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
    finally:
        try:
            client.execute_sync(f"MATCH (n:{gate_lbl}) DETACH DELETE n")
        except Exception:
            pass
        _cleanup_neo4j_ddl(client, (lbl,))
        _cleanup_graph_prefix(client, f"zz_fix120_py_{os.getpid()}_", (lbl, gate_lbl))


def test_live_postgres19_raw_sql_dollar_quoted_function(tmp_path: Path) -> None:
    _require_reachable("PostgreSQL 19", 5456)
    uri = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
    fn_name = f"zz_fix120_py_fn_{os.getpid()}"
    client = NativeClient(uri, min_idle=1, max_size=2)

    def _drop_all() -> None:
        for stmt in (
            f"DROP FUNCTION IF EXISTS {fn_name}(integer)",
            'DROP TABLE IF EXISTS "__voyager_migrations" CASCADE',
            'DROP TABLE IF EXISTS "__voyager_migration_lock" CASCADE',
            'DROP TABLE IF EXISTS "__voyager_migration_progress" CASCADE',
        ):
            try:
                client.execute_sync(stmt)
            except Exception:
                pass

    _drop_all()
    try:
        (tmp_path / "0001_zz_fn.up.sql").write_text(
            f"-- @voyager id: 0001_zz_fn\n"
            f"-- @voyager direction: upgrade\n"
            f"-- @voyager dialect: sql\n"
            f"CREATE OR REPLACE FUNCTION {fn_name}(x integer) RETURNS integer LANGUAGE plpgsql AS $$\n"
            f"BEGIN\n  RETURN x + 100;\nEND;\n$$;\nSELECT 1 AS ready;\n",
            encoding="utf-8",
        )
        (tmp_path / "0001_zz_fn.down.sql").write_text(
            f"-- @voyager id: 0001_zz_fn\n"
            f"-- @voyager direction: downgrade\n"
            f"-- @voyager dialect: sql\n"
            f"-- @voyager safety: destructive\n"
            f"DROP FUNCTION IF EXISTS {fn_name}(integer);\n",
            encoding="utf-8",
        )
        runner = MigrationRunner(uri, tmp_path)
        res = runner.upgrade()
        assert res["applied_revisions"] == ["0001_zz_fn"]
        assert res["executed_statements"] == 2
        with Session(uri) as sess:
            rows = sess.execute(f"SELECT {fn_name}(20) AS v").all()
            assert rows == [{"v": 120}]
        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
    finally:
        _drop_all()
        client.close()
