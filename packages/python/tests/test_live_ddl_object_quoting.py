"""Live DDL object-name quoting tests for PostgreSQL 19, Apache AGE, and embedded DuckDB.

Verifies that mixed-case (camelCase) and reserved-keyword constraint/index names
emitted by both ``SchemaManager`` and declarative migrations are double-quoted
(preserving case), idempotent when applied twice, dropped cleanly, and able to
drop objects created earlier in quoted mixed-case form.
"""

from __future__ import annotations

import json
import os
import socket
from pathlib import Path

import pytest
from conftest import get_test_host
from voyager_ogm import (
    Field,
    FullTextIndex,
    Mapped,
    NativeClient,
    Node,
    Query,
    Session,
    create_bridge,
    node,
)
from voyager_ogm.bridges import DuckDbBridge
from voyager_ogm.migrations import MigrationRunner, plan_migrations_offline
from voyager_ogm.schema import SchemaManager

pytestmark = pytest.mark.live

HOST = get_test_host()


def _require_or_skip(engine: str, port: int) -> None:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return
    except OSError:
        msg = f"{engine} is not reachable on {HOST}:{port}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {msg}")
        pytest.skip(msg)


def _write_revision(mig_dir: Path, payload: dict[str, object]) -> None:
    rev_id = str(payload["id"])
    (mig_dir / f"{rev_id}.json").write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def test_live_pg19_camelcase_constraint_and_index_schemamanager_and_migrations(
    tmp_path: Path,
) -> None:
    _require_or_skip("PostgreSQL 19", 5456)
    pid = os.getpid()
    label = f"ZzDdlpr5b2PyPg{pid}"
    table = label.lower()
    uq_name = f"uq_{table}_firstName"
    idx_name = f"idx_{table}_nickName"
    base_uri = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
    graph_name = f"zz_ddlpr5b2_py_pg_{pid}"
    uri = f"{base_uri}?graph={graph_name}"

    @node(label)
    class ZzDdlpr5b2PyPgModel(Node):
        uid: Mapped[str] = Field(primary_key=True)
        first_name: Mapped[str | None] = Field(name="firstName", unique=True)
        nick_name: Mapped[str | None] = Field(name="nickName", index=True)

    client = NativeClient(base_uri, min_idle=1, max_size=2)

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
        # 1. SchemaManager DDL: apply twice idempotently, check exact mixed-case catalog names, drop.
        for stmt in SchemaManager.generate_table_ddl(ZzDdlpr5b2PyPgModel, dialect="postgres"):
            client.execute_sync(stmt)

        with Session(base_uri, dialect="sql_pgq") as sess:
            SchemaManager.apply_schema(sess, ZzDdlpr5b2PyPgModel)
            SchemaManager.apply_schema(sess, ZzDdlpr5b2PyPgModel)

            # Direct execution without Python error absorption must also succeed twice.
            for stmt in SchemaManager.generate_constraint_ddl(
                ZzDdlpr5b2PyPgModel, dialect="postgres"
            ):
                assert f'ADD CONSTRAINT "{uq_name}"' in stmt
                assert f"conname = '{uq_name}'" in stmt
                client.execute_sync(stmt)
                client.execute_sync(stmt)
            for stmt in SchemaManager.generate_index_ddl(ZzDdlpr5b2PyPgModel, dialect="postgres"):
                assert f'CREATE INDEX IF NOT EXISTS "{idx_name}"' in stmt
                client.execute_sync(stmt)
                client.execute_sync(stmt)

            con_rows = client.execute_sync(
                f"SELECT conname::text AS n FROM pg_constraint "
                f"WHERE conrelid = '\"{table}\"'::regclass AND conname = '{uq_name}'"
            ).to_dicts()
            assert con_rows == [{"n": uq_name}]
            idx_rows = client.execute_sync(
                f"SELECT indexname::text AS n FROM pg_indexes "
                f"WHERE tablename = '{table}' AND indexname = '{idx_name}'"
            ).to_dicts()
            assert idx_rows == [{"n": idx_name}]

            SchemaManager.drop_constraints(sess, ZzDdlpr5b2PyPgModel)
            SchemaManager.drop_indexes(sess, ZzDdlpr5b2PyPgModel)

            assert (
                client.execute_sync(
                    f"SELECT count(*) AS c FROM pg_constraint "
                    f"WHERE conrelid = '\"{table}\"'::regclass AND conname = '{uq_name}'"
                ).to_dicts()[0]["c"]
                == 0
            )
            assert (
                client.execute_sync(
                    f"SELECT count(*) AS c FROM pg_indexes "
                    f"WHERE tablename = '{table}' AND indexname = '{idx_name}'"
                ).to_dicts()[0]["c"]
                == 0
            )

            # Legacy quoted mixed-case objects are found and dropped by SchemaManager DROP.
            client.execute_sync(
                f'ALTER TABLE "{table}" ADD CONSTRAINT "{uq_name}" UNIQUE ("firstName");'
            )
            client.execute_sync(f'CREATE INDEX "{idx_name}" ON "{table}" ("nickName");')
            SchemaManager.drop_constraints(sess, ZzDdlpr5b2PyPgModel)
            SchemaManager.drop_indexes(sess, ZzDdlpr5b2PyPgModel)
            assert (
                client.execute_sync(
                    f"SELECT count(*) AS c FROM pg_constraint "
                    f"WHERE conrelid = '\"{table}\"'::regclass AND conname = '{uq_name}'"
                ).to_dicts()[0]["c"]
                == 0
            )
            assert (
                client.execute_sync(
                    f"SELECT count(*) AS c FROM pg_indexes "
                    f"WHERE tablename = '{table}' AND indexname = '{idx_name}'"
                ).to_dicts()[0]["c"]
                == 0
            )

        # 2. MigrationRunner path: apply, verify idempotent re-run, downgrade drops them.
        client.execute_sync(f'DROP TABLE IF EXISTS "{table}" CASCADE')
        mig_dir = tmp_path / "pg_mig"
        mig_dir.mkdir()
        _write_revision(
            mig_dir,
            {
                "schema_version": 1,
                "id": "0001_zz_ddlpr5b2_py_pg",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "create_node",
                        "name": label,
                        "labels": [label],
                        "primary_key": "uid",
                        "properties": {
                            "uid": {"type": "STRING", "primary_key": True},
                            "firstName": {"type": "STRING", "unique": True},
                            "nickName": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
                "downgrade": [
                    {
                        "kind": "drop_node",
                        "name": label,
                        "labels": [label],
                        "primary_key": "uid",
                        "properties": {
                            "uid": {"type": "STRING", "primary_key": True},
                            "firstName": {"type": "STRING", "unique": True},
                            "nickName": {"type": "STRING", "indexed": True},
                        },
                    }
                ],
            },
        )
        runner = MigrationRunner(uri, mig_dir)
        plan = runner.plan()
        for stmt in plan["revisions"][0]["steps"][0]["statements"]:
            if stmt.startswith("DO $voyager$"):
                assert f'ADD CONSTRAINT "{uq_name}"' in stmt
                assert f"conname = '{uq_name}'" in stmt
        res = runner.upgrade()
        assert res["applied_revisions"] == ["0001_zz_ddlpr5b2_py_pg"]
        for stmt in plan["revisions"][0]["steps"][0]["statements"]:
            if stmt.startswith("DO $voyager$") or stmt.startswith("CREATE INDEX"):
                client.execute_sync(stmt)
        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
        assert (
            client.execute_sync(
                f"SELECT count(*) AS c FROM pg_indexes "
                f"WHERE tablename = '{table}' AND indexname = '{idx_name}'"
            ).to_dicts()[0]["c"]
            == 0
        )
    finally:
        _drop_all()
        client.close()


def test_live_age_camelcase_fulltext_index_schemamanager_and_migrations(
    tmp_path: Path,
) -> None:
    _require_or_skip("Apache AGE", 5455)
    psycopg = pytest.importorskip("psycopg")
    pid = os.getpid()
    graph_name = f"zz_ddlpr5b2_py_age_{pid}"
    label = f"ZzDdlpr5b2PyAge{pid}"
    idx_name = f"idx_{label}_firstName_fts"
    pg_uri = f"postgresql://postgres:voyagerpass123@{HOST}:5455/voyager_graph"
    age_uri = f"age://postgres:voyagerpass123@{HOST}:5455/voyager_graph?graph={graph_name}"

    @node(label)
    class ZzDdlpr5b2PyAgeDoc(Node):
        __fulltext_indexes__ = [
            FullTextIndex(["firstName"], name=idx_name),
        ]
        uid: Mapped[str] = Field(primary_key=True)
        first_name: Mapped[str] = Field(name="firstName")

    raw_conn = psycopg.connect(pg_uri, autocommit=True, connect_timeout=2)
    try:
        with raw_conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute(
                "SELECT count(*) FROM ag_catalog.ag_graph WHERE name = %s;",
                (graph_name,),
            )
            if cur.fetchone()[0] > 0:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph_name,))
            for bk in (
                "__voyager_migrations",
                "__voyager_migration_lock",
                "__voyager_migration_progress",
            ):
                cur.execute(f'DROP TABLE IF EXISTS public."{bk}" CASCADE;')

        bridge = create_bridge(pg_uri)
        with Session(bridge=bridge, dialect="age", graph_name=graph_name) as sess:
            doc = ZzDdlpr5b2PyAgeDoc.alias("d")
            sess.execute(
                Query.create(ZzDdlpr5b2PyAgeDoc(uid="1", first_name="Ada"), variable="d").return_(
                    doc.uid
                )
            )
            # SchemaManager create_indexes twice is idempotent and preserves case.
            SchemaManager.create_indexes(sess, ZzDdlpr5b2PyAgeDoc)
            SchemaManager.create_indexes(sess, ZzDdlpr5b2PyAgeDoc)

            with raw_conn.cursor() as cur:
                cur.execute(
                    "SELECT indexname FROM pg_indexes WHERE schemaname = %s AND indexname = %s;",
                    (graph_name, idx_name),
                )
                assert cur.fetchall() == [(idx_name,)]

            SchemaManager.drop_indexes(sess, ZzDdlpr5b2PyAgeDoc)
            with raw_conn.cursor() as cur:
                cur.execute(
                    "SELECT count(*) FROM pg_indexes WHERE schemaname = %s AND indexname = %s;",
                    (graph_name, idx_name),
                )
                assert cur.fetchone()[0] == 0

            # Legacy quoted mixed-case index is found and dropped by SchemaManager drop_indexes.
            with raw_conn.cursor() as cur:
                cur.execute(
                    f'CREATE INDEX "{idx_name}" ON "{graph_name}"."{label}" '
                    "USING gin (to_tsvector('english', (properties->>'firstName'::text)));"
                )
            SchemaManager.drop_indexes(sess, ZzDdlpr5b2PyAgeDoc)
            with raw_conn.cursor() as cur:
                cur.execute(
                    "SELECT count(*) FROM pg_indexes WHERE schemaname = %s AND indexname = %s;",
                    (graph_name, idx_name),
                )
                assert cur.fetchone()[0] == 0

        # MigrationRunner path on AGE.
        mig_dir = tmp_path / "age_mig"
        mig_dir.mkdir()
        _write_revision(
            mig_dir,
            {
                "schema_version": 1,
                "id": "0001_zz_ddlpr5b2_py_age",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "add_index",
                        "entity": "node",
                        "labels_or_types": [label],
                        "properties": ["firstName"],
                        "index_type": "FULLTEXT",
                        "name": idx_name,
                    }
                ],
                "downgrade": [
                    {
                        "kind": "drop_index",
                        "entity": "node",
                        "labels_or_types": [label],
                        "properties": ["firstName"],
                        "index_type": "FULLTEXT",
                        "name": idx_name,
                    }
                ],
            },
        )
        runner = MigrationRunner(age_uri, mig_dir)
        res = runner.upgrade()
        assert res["applied_revisions"] == ["0001_zz_ddlpr5b2_py_age"]
        with raw_conn.cursor() as cur:
            cur.execute(
                "SELECT indexname FROM pg_indexes WHERE schemaname = %s AND indexname = %s;",
                (graph_name, idx_name),
            )
            assert cur.fetchall() == [(idx_name,)]
        down = runner.downgrade(to="base", allow_destructive=True)
        assert down["current_revision"] is None
        with raw_conn.cursor() as cur:
            cur.execute(
                "SELECT count(*) FROM pg_indexes WHERE schemaname = %s AND indexname = %s;",
                (graph_name, idx_name),
            )
            assert cur.fetchone()[0] == 0
    finally:
        try:
            with raw_conn.cursor() as cur:
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph_name,))
                for bk in (
                    "__voyager_migrations",
                    "__voyager_migration_lock",
                    "__voyager_migration_progress",
                ):
                    cur.execute(f'DROP TABLE IF EXISTS public."{bk}" CASCADE;')
        finally:
            raw_conn.close()


def test_live_duckdb_camelcase_constraint_and_index_schemamanager_and_migrations(
    tmp_path: Path,
) -> None:
    duckdb = pytest.importorskip("duckdb")
    pid = os.getpid()
    label = f"ZzDdlpr5b2Duck{pid}"
    table = label.lower()
    uq_name = f"uq_{table}_firstName"
    idx_name = f"idx_{table}_nickName"

    @node(label)
    class ZzDdlpr5b2DuckModel(Node):
        uid: Mapped[str] = Field(primary_key=True)
        first_name: Mapped[str | None] = Field(name="firstName", unique=True)
        nick_name: Mapped[str | None] = Field(name="nickName", index=True)

    con = duckdb.connect(":memory:")
    bridge = DuckDbBridge(con)
    try:
        with Session(bridge=bridge, dialect="duck_pgq") as sess:
            for stmt in SchemaManager.generate_table_ddl(ZzDdlpr5b2DuckModel, dialect="duckdb"):
                sess.execute(stmt)

            # SchemaManager apply_schema twice is idempotent and preserves case.
            SchemaManager.apply_schema(sess, ZzDdlpr5b2DuckModel)
            SchemaManager.apply_schema(sess, ZzDdlpr5b2DuckModel)

            names = {
                row[0]
                for row in con.execute(
                    "SELECT index_name FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchall()
            }
            assert names == {uq_name, idx_name}

            SchemaManager.drop_constraints(sess, ZzDdlpr5b2DuckModel)
            SchemaManager.drop_indexes(sess, ZzDdlpr5b2DuckModel)
            assert (
                con.execute(
                    "SELECT count(*) FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchone()[0]
                == 0
            )

            # Legacy quoted mixed-case objects are found and dropped by SchemaManager DROP.
            con.execute(f'CREATE UNIQUE INDEX "{uq_name}" ON "{table}" ("firstName");')
            con.execute(f'CREATE INDEX "{idx_name}" ON "{table}" ("nickName");')
            SchemaManager.drop_constraints(sess, ZzDdlpr5b2DuckModel)
            SchemaManager.drop_indexes(sess, ZzDdlpr5b2DuckModel)
            assert (
                con.execute(
                    "SELECT count(*) FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchone()[0]
                == 0
            )

            # Migration path (compiled for duck_pgq): apply twice, drop, and drop quoted legacy.
            con.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE;')
            mig_dir = tmp_path / "duck_mig"
            mig_dir.mkdir()
            _write_revision(
                mig_dir,
                {
                    "schema_version": 1,
                    "id": "0001_zz_ddlpr5b2_duck_table",
                    "parent": None,
                    "upgrade": [
                        {
                            "kind": "create_node",
                            "name": label,
                            "labels": [label],
                            "primary_key": "uid",
                            "properties": {
                                "uid": {"type": "STRING", "primary_key": True},
                                "firstName": {"type": "STRING"},
                                "nickName": {"type": "STRING"},
                            },
                        },
                        {
                            "kind": "add_constraint",
                            "entity": "node",
                            "label_or_type": label,
                            "properties": ["firstName"],
                            "constraint_kind": "unique",
                        },
                        {
                            "kind": "add_index",
                            "entity": "node",
                            "labels_or_types": [label],
                            "properties": ["nickName"],
                            "index_type": "BTREE",
                        },
                    ],
                    "downgrade": [
                        {
                            "kind": "drop_index",
                            "entity": "node",
                            "labels_or_types": [label],
                            "properties": ["nickName"],
                            "index_type": "BTREE",
                        },
                        {
                            "kind": "drop_constraint",
                            "entity": "node",
                            "label_or_type": label,
                            "properties": ["firstName"],
                            "constraint_kind": "unique",
                        },
                    ],
                },
            )
            up_plan = plan_migrations_offline(mig_dir, "duck_pgq", direction="upgrade")
            for step in up_plan["revisions"][0]["steps"]:
                for stmt in step["statements"]:
                    sess.execute(stmt)
                    sess.execute(stmt)

            mig_names = {
                row[0]
                for row in con.execute(
                    "SELECT index_name FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchall()
            }
            assert mig_names == {uq_name, idx_name}

            down_plan = plan_migrations_offline(
                mig_dir,
                "duck_pgq",
                direction="downgrade",
                from_revision="0001_zz_ddlpr5b2_duck_table",
                allow_destructive=True,
            )
            for step in down_plan["revisions"][0]["steps"]:
                for stmt in step["statements"]:
                    sess.execute(stmt)
            assert (
                con.execute(
                    "SELECT count(*) FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchone()[0]
                == 0
            )

            # Re-create with quoted mixed-case form and drop via compiled DROP statements.
            con.execute(f'CREATE UNIQUE INDEX "{uq_name}" ON "{table}" ("firstName");')
            con.execute(f'CREATE INDEX "{idx_name}" ON "{table}" ("nickName");')
            for step in down_plan["revisions"][0]["steps"]:
                for stmt in step["statements"]:
                    sess.execute(stmt)
            assert (
                con.execute(
                    "SELECT count(*) FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchone()[0]
                == 0
            )
    finally:
        bridge.close()


def test_live_pg19_unreserved_keyword_object_names_caution_create_and_drop(
    tmp_path: Path,
) -> None:
    _require_or_skip("PostgreSQL 19", 5456)
    pid = os.getpid()
    label = f"ZzDdlpr5b3PyPgKw{pid}"
    table = label.lower()
    base_uri = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
    uri = base_uri
    client = NativeClient(base_uri, min_idle=1, max_size=2)

    def _drop_all() -> None:
        for stmt in (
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
        mig_dir = tmp_path / "pg_kw_live"
        mig_dir.mkdir()
        _write_revision(
            mig_dir,
            {
                "schema_version": 1,
                "id": "0001_zz_ddlpr5b3_table",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "create_node",
                        "name": label,
                        "labels": [label],
                        "properties": {
                            "id": {"type": "STRING", "nullable": False},
                            "email": {"type": "STRING", "nullable": True},
                            "tag": {"type": "STRING", "nullable": True},
                            "body": {"type": "STRING", "nullable": True},
                        },
                    }
                ],
                "downgrade": [
                    {
                        "kind": "drop_node",
                        "name": label,
                        "labels": [label],
                        "properties": {
                            "id": {"type": "STRING", "nullable": False},
                            "email": {"type": "STRING", "nullable": True},
                            "tag": {"type": "STRING", "nullable": True},
                            "body": {"type": "STRING", "nullable": True},
                        },
                    }
                ],
            },
        )
        _write_revision(
            mig_dir,
            {
                "schema_version": 1,
                "id": "0002_zz_ddlpr5b3_kw",
                "parent": "0001_zz_ddlpr5b3_table",
                "upgrade": [
                    {
                        "kind": "add_constraint",
                        "entity": "node",
                        "label_or_type": label,
                        "properties": ["id"],
                        "constraint_kind": "key",
                        "name": "update",
                    },
                    {
                        "kind": "add_index",
                        "entity": "node",
                        "labels_or_types": [label],
                        "properties": ["email", "tag"],
                        "index_type": "BTREE",
                        "name": "delete",
                    },
                    {
                        "kind": "add_index",
                        "entity": "node",
                        "labels_or_types": [label],
                        "properties": ["body"],
                        "index_type": "FULLTEXT",
                        "name": "return",
                    },
                ],
                "downgrade": [
                    {
                        "kind": "drop_index",
                        "entity": "node",
                        "labels_or_types": [label],
                        "properties": ["body"],
                        "index_type": "FULLTEXT",
                        "name": "return",
                    },
                    {
                        "kind": "drop_index",
                        "entity": "node",
                        "labels_or_types": [label],
                        "properties": ["email", "tag"],
                        "index_type": "BTREE",
                        "name": "delete",
                    },
                    {
                        "kind": "drop_constraint",
                        "entity": "node",
                        "label_or_type": label,
                        "properties": ["id"],
                        "constraint_kind": "key",
                        "name": "update",
                    },
                ],
            },
        )

        runner = MigrationRunner(uri, mig_dir, protected=True)
        plan = runner.plan()
        rev2_steps = plan["revisions"][1]["steps"]
        assert [s["safety"] for s in rev2_steps] == ["caution", "safe", "safe"]
        assert any(
            'ADD CONSTRAINT "update" PRIMARY KEY' in stmt for stmt in rev2_steps[0]["statements"]
        ), rev2_steps[0]["statements"]
        assert any(
            'CREATE INDEX IF NOT EXISTS "delete"' in stmt for stmt in rev2_steps[1]["statements"]
        ), rev2_steps[1]["statements"]
        assert any(
            'CREATE INDEX IF NOT EXISTS "return"' in stmt for stmt in rev2_steps[2]["statements"]
        ), rev2_steps[2]["statements"]

        res = runner.upgrade()
        assert res["applied_revisions"] == [
            "0001_zz_ddlpr5b3_table",
            "0002_zz_ddlpr5b3_kw",
        ]
        assert client.execute_sync(
            f"SELECT conname::text AS n FROM pg_constraint "
            f"WHERE conrelid = '\"{table}\"'::regclass AND conname = 'update'"
        ).to_dicts() == [{"n": "update"}]
        assert client.execute_sync(
            f"SELECT indexname::text AS n FROM pg_indexes "
            f"WHERE tablename = '{table}' AND indexname IN ('delete', 'return') ORDER BY 1"
        ).to_dicts() == [{"n": "delete"}, {"n": "return"}]

        down = runner.downgrade(to="0001_zz_ddlpr5b3_table", allow_destructive=True)
        assert down["current_revision"] == "0001_zz_ddlpr5b3_table"
        assert (
            client.execute_sync(
                f"SELECT count(*) AS c FROM pg_constraint "
                f"WHERE conrelid = '\"{table}\"'::regclass AND conname = 'update'"
            ).to_dicts()[0]["c"]
            == 0
        )
        assert (
            client.execute_sync(
                f"SELECT count(*) AS c FROM pg_indexes "
                f"WHERE tablename = '{table}' AND indexname IN ('delete', 'return')"
            ).to_dicts()[0]["c"]
            == 0
        )
    finally:
        _drop_all()
        client.close()


def test_live_duckdb_unreserved_keyword_object_names_caution_create_and_drop(
    tmp_path: Path,
) -> None:
    duckdb = pytest.importorskip("duckdb")
    pid = os.getpid()
    label = f"ZzDdlpr5b3DuckKw{pid}"
    table = label.lower()

    con = duckdb.connect(":memory:")
    bridge = DuckDbBridge(con)
    try:
        with Session(bridge=bridge, dialect="duck_pgq") as sess:
            mig_dir = tmp_path / "duck_kw_live"
            mig_dir.mkdir()
            _write_revision(
                mig_dir,
                {
                    "schema_version": 1,
                    "id": "0001_zz_ddlpr5b3_duck_kw",
                    "parent": None,
                    "upgrade": [
                        {
                            "kind": "create_node",
                            "name": label,
                            "labels": [label],
                            "primary_key": "id",
                            "properties": {
                                "id": {"type": "STRING", "primary_key": True},
                                "email": {"type": "STRING"},
                                "tag": {"type": "STRING"},
                            },
                        },
                        {
                            "kind": "add_constraint",
                            "entity": "node",
                            "label_or_type": label,
                            "properties": ["email"],
                            "constraint_kind": "unique",
                            "name": "copy",
                        },
                        {
                            "kind": "add_index",
                            "entity": "node",
                            "labels_or_types": [label],
                            "properties": ["email", "tag"],
                            "index_type": "BTREE",
                            "name": "update",
                        },
                    ],
                    "downgrade": [
                        {
                            "kind": "drop_index",
                            "entity": "node",
                            "labels_or_types": [label],
                            "properties": ["email", "tag"],
                            "index_type": "BTREE",
                            "name": "update",
                        },
                        {
                            "kind": "drop_constraint",
                            "entity": "node",
                            "label_or_type": label,
                            "properties": ["email"],
                            "constraint_kind": "unique",
                            "name": "copy",
                        },
                    ],
                },
            )

            up_plan = plan_migrations_offline(
                mig_dir, "duck_pgq", direction="upgrade", protected=True
            )
            up_steps = up_plan["revisions"][0]["steps"]
            assert [s["safety"] for s in up_steps] == ["safe", "caution", "safe"]
            assert 'CREATE UNIQUE INDEX IF NOT EXISTS "copy"' in up_steps[1]["statements"][0]
            assert 'CREATE INDEX IF NOT EXISTS "update"' in up_steps[2]["statements"][0]

            for step in up_steps:
                for stmt in step["statements"]:
                    sess.execute(stmt)
                    sess.execute(stmt)

            names = {
                row[0]
                for row in con.execute(
                    "SELECT index_name FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchall()
            }
            assert names == {"copy", "update"}

            down_plan = plan_migrations_offline(
                mig_dir,
                "duck_pgq",
                direction="downgrade",
                from_revision="0001_zz_ddlpr5b3_duck_kw",
                allow_destructive=True,
            )
            for step in down_plan["revisions"][0]["steps"]:
                for stmt in step["statements"]:
                    sess.execute(stmt)
            assert (
                con.execute(
                    "SELECT count(*) FROM duckdb_indexes() WHERE table_name = ?",
                    [table],
                ).fetchone()[0]
                == 0
            )
    finally:
        bridge.close()
