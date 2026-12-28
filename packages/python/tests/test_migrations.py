"""Offline unit tests for the versioned migrations Python API (#120)."""

from __future__ import annotations

import json
from pathlib import Path

import pytest
import voyager_ogm
from voyager_ogm import (
    MigrationRunner,
    VoyagerError,
    drift_report,
    lint_migrations,
    plan_migrations_offline,
    validate_migrations,
)
from voyager_ogm.errors import VoyagerMigrationWarning


def _write_sample_chain(root: Path) -> None:
    rev1 = {
        "schema_version": 1,
        "id": "0001_init",
        "parent": None,
        "description": "Create ZzMig120User label",
        "upgrade": [
            {
                "kind": "create_node",
                "name": "ZzMig120User",
                "labels": ["ZzMig120User"],
                "primary_key": "uid",
                "properties": {
                    "uid": {"type": "STRING", "primary_key": True, "nullable": False},
                    "email": {"type": "STRING", "unique": True},
                    "name": {"type": "STRING", "indexed": True},
                },
            }
        ],
        "downgrade": [
            {
                "kind": "drop_node",
                "name": "ZzMig120User",
                "labels": ["ZzMig120User"],
                "primary_key": "uid",
                "properties": {
                    "uid": {"type": "STRING", "primary_key": True, "nullable": False},
                    "email": {"type": "STRING", "unique": True},
                    "name": {"type": "STRING", "indexed": True},
                },
            }
        ],
    }
    rev2 = {
        "schema_version": 1,
        "id": "0002_add_bio",
        "parent": "0001_init",
        "description": "Add bio property index",
        "upgrade": [
            {
                "kind": "add_index",
                "entity": "node",
                "labels_or_types": ["ZzMig120User"],
                "properties": ["bio"],
                "index_type": "BTREE",
            }
        ],
        "downgrade": [
            {
                "kind": "drop_index",
                "entity": "node",
                "labels_or_types": ["ZzMig120User"],
                "properties": ["bio"],
                "index_type": "BTREE",
            }
        ],
    }
    (root / "0001_init.json").write_text(json.dumps(rev1, indent=2) + "\n", encoding="utf-8")
    (root / "0002_add_bio.json").write_text(json.dumps(rev2, indent=2) + "\n", encoding="utf-8")


def test_migration_symbols_in_all() -> None:
    for symbol in (
        "MigrationRunner",
        "drift_report",
        "lint_migrations",
        "plan_migrations_offline",
        "validate_migrations",
    ):
        assert symbol in voyager_ogm.__all__
        assert hasattr(voyager_ogm, symbol)


def test_offline_lint_and_plan_multiple_engines(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)

    lint = lint_migrations(tmp_path, engine="neo4j")
    assert lint["valid"] is True
    assert lint["revision_ids"] == ["0001_init", "0002_add_bio"]

    with pytest.raises(VoyagerError) as exc_comm:
        plan_migrations_offline(tmp_path, "neo4j", edition="community")
    assert exc_comm.value.code == "SCHEMA_ERROR"

    with pytest.warns(VoyagerMigrationWarning, match="MIGRATION_STEP_WARNING"):
        plan_neo4j = plan_migrations_offline(
            tmp_path, "neo4j", edition="community", allow_unsupported=True
        )
    assert plan_neo4j["direction"] == "upgrade"
    assert plan_neo4j["plan_hash"].startswith("sha256:")
    assert [rev["id"] for rev in plan_neo4j["revisions"]] == ["0001_init", "0002_add_bio"]
    assert plan_neo4j["has_destructive"] is False
    assert plan_neo4j["has_unsupported"] is True
    assert any(
        "CREATE CONSTRAINT" in s for s in plan_neo4j["revisions"][0]["steps"][0]["statements"]
    )

    plan_pgq = plan_migrations_offline(tmp_path, "postgresql", graph_name="zz_mig120_graph")
    pg_stmts = [
        stmt
        for rev in plan_pgq["revisions"]
        for step in rev["steps"]
        for stmt in step["statements"]
    ]
    assert any("CREATE TABLE IF NOT EXISTS" in s for s in pg_stmts)
    assert any("CREATE PROPERTY GRAPH" in s for s in pg_stmts)


def test_validate_and_checksum_tamper_detection(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)

    res = validate_migrations(tmp_path, write_sum=True)
    assert res["valid"] is True
    assert res["wrote_sum"] is True
    assert res["checksum_manifest_present"] is True
    assert (tmp_path / "voyager.sum").is_file()

    # Modifying an already-summed revision must raise MIGRATION_CHECKSUM_MISMATCH.
    original = json.loads((tmp_path / "0001_init.json").read_text(encoding="utf-8"))
    original["description"] = "Tampered after voyager.sum"
    (tmp_path / "0001_init.json").write_text(
        json.dumps(original, indent=2) + "\n", encoding="utf-8"
    )

    with pytest.raises(VoyagerError) as exc_info:
        validate_migrations(tmp_path)
    assert exc_info.value.code == "MIGRATION_CHECKSUM_MISMATCH"


def test_protected_guardrail_blocks_destructive_downgrade(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)

    with pytest.raises(VoyagerError) as exc_info:
        plan_migrations_offline(
            tmp_path,
            "neo4j",
            direction="downgrade",
            from_revision="0002_add_bio",
            to="base",
            protected=True,
        )
    assert exc_info.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    allowed = plan_migrations_offline(
        tmp_path,
        "neo4j",
        direction="downgrade",
        from_revision="0002_add_bio",
        to="base",
        protected=True,
        allow_destructive=True,
    )
    assert allowed["has_destructive"] is True
    assert [rev["id"] for rev in allowed["revisions"]] == ["0002_add_bio", "0001_init"]


def test_runner_and_drift_reject_duckdb_with_coded_error(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)
    runner = MigrationRunner("duckdb:///local.db", tmp_path)

    with pytest.raises(VoyagerError) as exc_status:
        runner.status()
    assert exc_status.value.code == "UNSUPPORTED_FEATURE"

    with pytest.raises(VoyagerError) as exc_drift:
        drift_report("duckdb:///local.db", [])
    assert exc_drift.value.code == "UNSUPPORTED_FEATURE"


def test_runner_input_validation(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)
    with pytest.raises(ValueError, match="lock_ttl_seconds"):
        MigrationRunner("bolt://localhost:7687", tmp_path, lock_ttl_seconds=0)

    runner = MigrationRunner("bolt://localhost:7687", tmp_path)
    with pytest.raises(ValueError, match="sample_size"):
        runner.drift([], sample_size=-1)

    with pytest.raises(VoyagerError) as exc_dir:
        plan_migrations_offline(tmp_path, "neo4j", direction="sideways")
    assert exc_dir.value.code == "MIGRATION_ERROR"

    with pytest.raises(ValueError, match="lock_ttl_seconds"):
        MigrationRunner("bolt://localhost:7687", tmp_path, lock_ttl_seconds=1)


def test_validate_requires_sum_manifest_unless_allowed(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)
    missing = validate_migrations(tmp_path)
    assert missing["valid"] is False
    assert missing["checksum_manifest_present"] is False
    assert missing["errors"]

    allowed = validate_migrations(tmp_path, allow_missing_sum=True)
    assert allowed["valid"] is True
    assert allowed["checksum_manifest_present"] is False


def test_plan_emits_migration_step_warnings_and_silenceable(tmp_path: Path) -> None:
    import warnings

    rev = {
        "schema_version": 1,
        "id": "0001_type_c",
        "parent": None,
        "upgrade": [
            {
                "kind": "create_node",
                "name": "ZzWarnNode",
                "labels": ["ZzWarnNode"],
                "primary_key": "uid",
                "properties": {
                    "uid": {"type": "STRING", "primary_key": True, "nullable": False},
                    "age": {"type": "INTEGER", "type_constraint": True},
                },
            }
        ],
        "downgrade": [],
    }
    (tmp_path / "0001_type_c.json").write_text(json.dumps(rev), encoding="utf-8")

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        plan = plan_migrations_offline(
            tmp_path,
            "neo4j",
            edition="community",
            allow_unsupported=True,
        )
    assert plan["revisions"][0]["steps"][0]["unsupported"]
    mig_warnings = [w for w in caught if issubclass(w.category, VoyagerMigrationWarning)]
    assert mig_warnings
    assert "MIGRATION_STEP_WARNING" in str(mig_warnings[0].message)

    with warnings.catch_warnings(record=True) as caught_silenced:
        warnings.simplefilter("always")
        voyager_ogm.silence_warning("MIGRATION_STEP_WARNING")
        plan_migrations_offline(
            tmp_path,
            "neo4j",
            edition="community",
            allow_unsupported=True,
        )
    assert not [w for w in caught_silenced if issubclass(w.category, VoyagerMigrationWarning)]


def test_migration_logger_receives_bridged_rust_tracing_events(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    import logging

    _write_sample_chain(tmp_path)
    with (
        caplog.at_level(logging.INFO, logger="voyager_ogm.migrations"),
        pytest.warns(VoyagerMigrationWarning, match="MIGRATION_STEP_WARNING"),
    ):
        plan_migrations_offline(tmp_path, "neo4j", allow_unsupported=True)

    assert any(
        r.name == "voyager_ogm.migrations" and "compile_plan" in r.message for r in caplog.records
    )


def test_migration_logging_filter_redaction_and_explicit_enable(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    import logging

    from voyager_ogm.migrations import enable_migration_logging

    secret = "s3cr3t_py_raw_mig_token"
    (tmp_path / "0001_raw.cypher").write_text(
        f"-- @voyager id: 0001_raw\n"
        f"-- @voyager dialect: cypher\n"
        f"-- @voyager safety: caution\n"
        f"-- @voyager upgrade\n"
        f"RETURN '{secret}' AS token;\n",
        encoding="utf-8",
    )

    enable_migration_logging()

    caplog.clear()
    with caplog.at_level(logging.INFO, logger="voyager_ogm.migrations"):
        plan_migrations_offline(tmp_path, "neo4j", allow_unsupported=True)
    assert not any(r.levelno == logging.DEBUG for r in caplog.records)
    assert not any(secret in r.getMessage() for r in caplog.records)

    caplog.clear()
    with caplog.at_level(logging.DEBUG, logger="voyager_ogm.migrations"):
        plan_migrations_offline(tmp_path, "neo4j", allow_unsupported=True)
    assert any(
        r.levelno == logging.DEBUG and "Compiled migration plan" in r.message
        for r in caplog.records
    )
    assert not any(secret in r.getMessage() for r in caplog.records)


def test_plan_hash_includes_database_and_graph_name(tmp_path: Path) -> None:
    _write_sample_chain(tmp_path)
    p_a = plan_migrations_offline(
        tmp_path, "neo4j", edition="enterprise", database="db_alpha", allow_unsupported=True
    )
    p_b = plan_migrations_offline(
        tmp_path, "neo4j", edition="enterprise", database="db_beta", allow_unsupported=True
    )
    assert p_a["plan_hash"] != p_b["plan_hash"]

    p_g1 = plan_migrations_offline(tmp_path, "falkordb", graph_name="g_one", allow_unsupported=True)
    p_g2 = plan_migrations_offline(tmp_path, "falkordb", graph_name="g_two", allow_unsupported=True)
    assert p_g1["plan_hash"] != p_g2["plan_hash"]


def test_raw_sql_escaping_and_safety_safe_rejection(tmp_path: Path) -> None:
    sql_dir = tmp_path / "sql"
    sql_dir.mkdir()
    (sql_dir / "0001_sql.sql").write_text(
        "-- @voyager id: 0001_sql\n"
        "-- @voyager dialect: sql\n"
        "-- @voyager safety: caution\n"
        "-- @voyager upgrade\n"
        "SELECT '\\\\';\n"
        "SELECT 2;\n",
        encoding="utf-8",
    )
    plan = plan_migrations_offline(sql_dir, "postgres19")
    assert plan["revisions"][0]["steps"][0]["statements"] == ["SELECT '\\\\'", "SELECT 2"]

    bad_dir = tmp_path / "bad_safe"
    bad_dir.mkdir()
    (bad_dir / "0001_bad.sql").write_text(
        "-- @voyager id: 0001_bad\n"
        "-- @voyager dialect: sql\n"
        "-- @voyager safety: safe\n"
        "-- @voyager upgrade\n"
        "SELECT 1;\n",
        encoding="utf-8",
    )
    with pytest.raises(VoyagerError) as exc_safe:
        plan_migrations_offline(bad_dir, "postgres19")
    err_msg = str(exc_safe.value).lower()
    assert "caution" in err_msg and "destructive" in err_msg


def test_raw_bom_prefixed_file_loads_and_malformed_header_fails(tmp_path: Path) -> None:
    header = "-- @voyager id: 0001_bom\n-- @voyager dialect: sql\n"
    bom_dir = tmp_path / "bom"
    bom_dir.mkdir()
    (bom_dir / "0001_bom.sql").write_text("\ufeff" + header + "SELECT 1;\n", encoding="utf-8")
    plain_dir = tmp_path / "plain"
    plain_dir.mkdir()
    (plain_dir / "0001_bom.sql").write_text(header + "SELECT 1;\n", encoding="utf-8")

    bom_plan = plan_migrations_offline(bom_dir, "postgres19")
    plain_plan = plan_migrations_offline(plain_dir, "postgres19")
    assert bom_plan["revisions"][0]["steps"][0]["statements"] == ["SELECT 1"]
    assert bom_plan["plan_hash"] == plain_plan["plan_hash"]

    bad_dir = tmp_path / "bad_header"
    bad_dir.mkdir()
    (bad_dir / "0001_bad.sql").write_text(
        "-- @voyager direction: upgrade\nSELECT 1;\n", encoding="utf-8"
    )
    with pytest.raises(VoyagerError) as exc_bad:
        plan_migrations_offline(bad_dir, "postgres19")
    assert exc_bad.value.code == "MIGRATION_ERROR"
    message = str(exc_bad.value)
    assert "0001_bad.sql" in message and "line 1" in message, message


def test_raw_cypher_targets_without_dialect_and_default_database_hash(tmp_path: Path) -> None:
    raw_dir = tmp_path / "raw_cypher"
    raw_dir.mkdir()
    (raw_dir / "0001_raw.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_raw",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "statement": "RETURN 'a\\'b;c' AS x; RETURN 2 AS y;",
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    for engine in ("neo4j_community", "neo4j_enterprise", "memgraph", "falkordb"):
        plan = plan_migrations_offline(raw_dir, engine)
        assert plan["revisions"][0]["steps"][0]["statements"] == [
            "RETURN 'a\\'b;c' AS x",
            "RETURN 2 AS y",
        ], engine

    assert (
        plan_migrations_offline(raw_dir, "neo4j_community")["plan_hash"]
        == plan_migrations_offline(raw_dir, "neo4j_community", database="neo4j")["plan_hash"]
    )

    # PostgreSQL 19 uses standard_conforming_strings = on, so a Cypher `\'` escape is an
    # unterminated SQL string literal and fails closed instead of consuming to EOF.
    with pytest.raises(VoyagerError) as exc_pg:
        plan_migrations_offline(raw_dir, "postgres19")
    assert exc_pg.value.code == "MIGRATION_ERROR"

    sql_dir = tmp_path / "raw_sql"
    sql_dir.mkdir()
    (sql_dir / "0001_raw.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_raw",
                "parent": None,
                "upgrade": [{"kind": "raw", "statement": "SELECT 1 AS x;"}],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    assert (
        plan_migrations_offline(sql_dir, "postgres19")["plan_hash"]
        == plan_migrations_offline(sql_dir, "postgres19", database="postgres")["plan_hash"]
    )


def test_live_required_helper_fails_instead_of_skipping() -> None:
    import socket

    import test_live_migrations

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        closed_port = sock.getsockname()[1]

    with pytest.raises(pytest.skip.Exception):
        test_live_migrations._require_reachable("ClosedTestEngine", closed_port, required=False)

    with pytest.raises(pytest.fail.Exception, match="VOYAGER_LIVE_REQUIRED"):
        test_live_migrations._require_reachable("ClosedTestEngine", closed_port, required=True)


def test_protected_plan_blocks_destructive_string_and_escape_bodies(tmp_path: Path) -> None:
    sql_cases = [
        ("inline_do_str", "raw", "DO 'BEGIN DROP TABLE zz_lexfix8_t; END'"),
        ("inline_do_esc", "raw", "DO E'BEGIN DROP TABLE zz_lexfix8_t; END'"),
        (
            "inline_do_e_unicode",
            "raw",
            r"DO E'BEGIN \u0044ROP TABLE zz_mig1_t; END'",
        ),
        (
            "inline_do_e_unicode_long",
            "raw",
            r"DO E'BEGIN \U00000044ROP TABLE zz_mig1_t; END'",
        ),
        (
            "inline_do_u_amp",
            "raw",
            r"DO U&'BEGIN \0044ROP TABLE zz_mig1_t; END'",
        ),
        (
            "inline_do_u_amp_plus",
            "raw",
            r"DO U&'BEGIN \+000044ROP TABLE zz_mig1_t; END'",
        ),
        (
            "inline_do_u_amp_uescape",
            "raw",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE '!'",
        ),
        (
            "inline_do_uescape_e_hex",
            "raw",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'\x21'",
        ),
        (
            "inline_do_uescape_e_octal",
            "raw",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'\041'",
        ),
        (
            "inline_do_uescape_e_bang",
            "raw",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'\!'",
        ),
        (
            "inline_do_uescape_dollar_tag",
            "raw",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE $q$!$q$",
        ),
        (
            "inline_do_uescape_dollar",
            "raw",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE $$!$$",
        ),
        (
            "inline_do_plain_backslash",
            "raw",
            r"DO 'BEGIN \u0044ROP TABLE zz_mig1_t; END'",
        ),
        ("rawfile_do_str", "raw_file", "DO 'BEGIN DROP TABLE zz_lexfix8_t; END';\n"),
        ("rawfile_do_esc", "raw_file", "DO E'BEGIN DROP TABLE zz_lexfix8_t; END';\n"),
    ]
    for name, kind, body in sql_cases:
        mig_dir = tmp_path / name
        mig_dir.mkdir()
        if kind == "raw":
            step = {"kind": "raw", "dialect": "sql", "statements": [body]}
        else:
            (mig_dir / "step.sql").write_text(body, encoding="utf-8")
            step = {"kind": "raw_file", "dialect": "sql", "path": "step.sql"}
        (mig_dir / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [step],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        with pytest.raises(VoyagerError) as exc_info:
            plan_migrations_offline(mig_dir, "postgres19", protected=True)
        assert exc_info.value.code == "MIGRATION_GUARDRAIL_BLOCKED", name

    cypher_dir = tmp_path / "cypher_apoc_runwrite"
    cypher_dir.mkdir()
    (cypher_dir / "0001_init.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_init",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "cypher",
                        "statements": ["CALL apoc.cypher.runWrite('MATCH (n) DETACH DELETE n')"],
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(VoyagerError) as exc_cypher:
        plan_migrations_offline(cypher_dir, "neo4j_community", protected=True)
    assert exc_cypher.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    # A Cypher string literal is decoded with Cypher escapes before the scan.
    cypher_escaped_dir = tmp_path / "cypher_apoc_doit_escaped"
    cypher_escaped_dir.mkdir()
    (cypher_escaped_dir / "0001_init.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_init",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "cypher",
                        "statements": [
                            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u0044ELETE n', {})"
                        ],
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(VoyagerError) as exc_cypher_escaped:
        plan_migrations_offline(cypher_escaped_dir, "neo4j_community", protected=True)
    assert exc_cypher_escaped.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    age_dir = tmp_path / "age_quoted_cypher"
    age_dir.mkdir()
    (age_dir / "0001_init.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_init",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "age",
                        "statements": [
                            "SELECT * FROM ag_catalog.\"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)"
                        ],
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(VoyagerError) as exc_age:
        plan_migrations_offline(age_dir, "age", protected=True)
    assert exc_age.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    age_forms = [
        (
            "age_unicode_fn",
            r"""SELECT * FROM ag_catalog.U&"cypher"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)""",
        ),
        (
            "age_unicode_fn_escaped",
            r"""SELECT * FROM u&"\0063ypher"('g', $$ MATCH (a)--(b) REMOVE a.x $$) AS (v agtype)""",
        ),
        (
            "age_unicode_schema",
            r"""SELECT * FROM U&"ag_catalog".cypher('g', $$ MATCH (a)--(b) DELETE a $$) AS (v agtype)""",
        ),
        ("age_plain_backslash", r"""DO 'BEGIN \u0044ROP TABLE zz_mig1_t; END'"""),
        (
            "age_unicode_fn_dollar_uescape",
            r"""SELECT * FROM U&"!0063ypher" UESCAPE $$!$$('g', $$ MATCH (a)--(b) DELETE a $$) AS (v agtype)""",
        ),
        (
            "age_plain_name_dollar_uescape",
            r"""SELECT * FROM U&"cypher" UESCAPE $$!$$('g', $$ MATCH (a)--(b) REMOVE a.x $$) AS (v agtype)""",
        ),
    ]
    for name, statement in age_forms:
        form_dir = tmp_path / name
        form_dir.mkdir()
        (form_dir / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [
                        {
                            "kind": "raw",
                            "dialect": "age",
                            "statements": [statement],
                        }
                    ],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        with pytest.raises(VoyagerError) as exc_form:
            plan_migrations_offline(form_dir, "age", protected=True)
        assert exc_form.value.code == "MIGRATION_GUARDRAIL_BLOCKED", name


def test_plan_protected_blocks_comment_boundary_escapes(tmp_path: Path) -> None:
    statements = [
        r"MATCH (n:ZzMigBoundary) /* x \u002a\u002f DELETE n",
        r"MATCH (n:ZzMigBoundary) /* x \u002a\u002f \u0044ELETE n",
        "MATCH (n:ZzMigBoundary) /* /* */ DETACH DELETE n",
        "MATCH (n:ZzMigBoundary) // note \\u000aDELETE n",
        "MATCH (n:ZzMigBoundary) // note \\u000dDELETE n",
        "MATCH (n:ZzMigBoundary) // note \\u000a\\u0044ELETE n",
        "MATCH (n:ZzMigBoundary) // note \\u000d\\u0044ELETE n",
    ]
    for index, statement in enumerate(statements):
        mig_dir = tmp_path / f"boundary_{index}"
        mig_dir.mkdir()
        (mig_dir / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [
                        {
                            "kind": "raw",
                            "dialect": "cypher",
                            "statement": statement,
                        }
                    ],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        with pytest.raises(VoyagerError) as exc_boundary:
            plan_migrations_offline(mig_dir, "neo4j_community", protected=True)
        assert exc_boundary.value.code == "MIGRATION_GUARDRAIL_BLOCKED", statement


def test_plan_keeps_single_decode_for_comment_boundary_text(tmp_path: Path) -> None:
    # A valid block comment with \u005c followed by u002f decodes only once
    # (the escape after * stays literal comment text instead of closing */).
    safe_dir = tmp_path / "single_decode_comment"
    safe_dir.mkdir()
    (safe_dir / "0001_init.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_init",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "cypher",
                        "statement": r"MATCH (n:ZzMigBoundary) /* x \u002a\u005cu002f DETACH DELETE n */ RETURN n",
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    safe_plan = plan_migrations_offline(safe_dir, "neo4j_community", protected=True)
    safe_step = safe_plan["revisions"][0]["steps"][0]
    safe_safety = safe_step["safety"]
    assert (
        safe_safety["classification"] if isinstance(safe_safety, dict) else safe_safety
    ) == "caution"

    # Single-decoding \u005cu0044ELETE yields \u0044ELETE (no second decode to DELETE).
    mig_dir = tmp_path / "single_decode"
    mig_dir.mkdir()
    (mig_dir / "0001_init.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_init",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "dialect": "cypher",
                        "statement": r"MATCH (n:ZzMigBoundary) \u005cu0044ELETE n",
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    plan = plan_migrations_offline(mig_dir, "neo4j_community", protected=True)
    step = plan["revisions"][0]["steps"][0]
    safety = step["safety"]
    assert (safety["classification"] if isinstance(safety, dict) else safety) == "caution"


def test_plan_keeps_multi_statement_edge_escapes(tmp_path: Path) -> None:
    cases = [
        (
            "trailing_space",
            "MATCH (n:ZzMigBoundary) RETURN n\\u0020; MATCH (m:ZzMigBoundary) RETURN m",
            [
                "MATCH (n:ZzMigBoundary) RETURN n\\u0020",
                "MATCH (m:ZzMigBoundary) RETURN m",
            ],
        ),
        (
            "leading_lf",
            "MATCH (n:ZzMigBoundary) RETURN n; \\u000aMATCH (m:ZzMigBoundary) RETURN m",
            [
                "MATCH (n:ZzMigBoundary) RETURN n",
                "\\u000aMATCH (m:ZzMigBoundary) RETURN m",
            ],
        ),
    ]
    for name, statement, expected in cases:
        mig_dir = tmp_path / name
        mig_dir.mkdir()
        (mig_dir / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": statement}],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        plan = plan_migrations_offline(mig_dir, "neo4j_community")
        step = plan["revisions"][0]["steps"][0]
        assert step["statements"] == expected, name
        safety = step["safety"]
        assert (safety["classification"] if isinstance(safety, dict) else safety) == "caution", name


def test_plan_keeps_string_literal_statements_that_do_not_decode(tmp_path: Path) -> None:
    cases = [
        ("memgraph_sq", "memgraph", "memgraph", "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z"),
        ("falkordb_sq", "falkordb", "falkordb", "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z"),
        ("memgraph_unset", "memgraph", None, "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z"),
        (
            "falkordb_dq",
            "falkordb",
            "falkordb",
            'RETURN 1 AS x, "a\\u0022b" AS y; RETURN 2 AS z',
        ),
    ]
    for name, engine, dialect, statement in cases:
        mig_dir = tmp_path / name
        mig_dir.mkdir()
        raw_step = {"kind": "raw", "statement": statement}
        if dialect is not None:
            raw_step["dialect"] = dialect
        (mig_dir / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [raw_step],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        plan = plan_migrations_offline(mig_dir, engine)
        step = plan["revisions"][0]["steps"][0]
        assert step["statements"] == [statement.split("; ")[0], "RETURN 2 AS z"], name
        safety = step["safety"]
        assert (safety["classification"] if isinstance(safety, dict) else safety) == "caution", name


def test_plan_classifies_whole_step_when_one_statement_does_not_decode(tmp_path: Path) -> None:
    statement = "RETURN 1 AS 'a\\u0027b'; MATCH (m:ZzMigBoundary) // note \\u000aDELETE m"
    mig_dir = tmp_path / "mixed_decode"
    mig_dir.mkdir()
    (mig_dir / "0001_init.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_init",
                "parent": None,
                "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": statement}],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    plan = plan_migrations_offline(
        mig_dir, "neo4j_community", protected=True, allow_destructive=True
    )
    step = plan["revisions"][0]["steps"][0]
    assert step["statements"] == [
        "RETURN 1 AS 'a\\u0027b'",
        "MATCH (m:ZzMigBoundary)",
    ]
    safety = step["safety"]
    assert (safety["classification"] if isinstance(safety, dict) else safety) == "destructive"
    with pytest.raises(VoyagerError) as exc_mixed:
        plan_migrations_offline(mig_dir, "neo4j_community", protected=True)
    assert exc_mixed.value.code == "MIGRATION_GUARDRAIL_BLOCKED"


def _write_raw_migration(root: Path, kind: str, body: str) -> None:
    if kind == "inline":
        (root / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": body}],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
    elif kind == "raw_file":
        (root / "step.cypher").write_text(body + "\n", encoding="utf-8", newline="")
        (root / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": None,
                    "upgrade": [{"kind": "raw_file", "dialect": "cypher", "path": "step.cypher"}],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
    elif kind == "standalone":
        (root / "0001_init.cypher").write_text(
            "// @voyager id: 0001_init\n// @voyager dialect: cypher\n" + body + "\n",
            encoding="utf-8",
            newline="",
        )
    else:
        raise AssertionError(kind)


def test_plan_reads_stored_statements_outside_comments(tmp_path: Path) -> None:
    patterns = [
        (
            "comment_breaks_whole_decode",
            r"MATCH (n:ZzMigStored) \u0044ELETE n // note \u000a'",
            r"MATCH (n:ZzMigStored) \u0044ELETE n",
        ),
        (
            "comment_hides_whole_decode",
            r"MATCH (n:ZzMigStored) /* \u002a\u002f\u002f\u002f */ \u0044ELETE n",
            r"MATCH (n:ZzMigStored)  \u0044ELETE n",
        ),
    ]
    for name, body, stored in patterns:
        for kind in ("inline", "raw_file", "standalone"):
            root = tmp_path / f"{name}_{kind}"
            root.mkdir()
            _write_raw_migration(root, kind, body)
            plan = plan_migrations_offline(root, "neo4j_community")
            step = plan["revisions"][0]["steps"][0]
            assert step["statements"] == [stored], (name, kind, step["statements"])
            safety = step["safety"]
            assert (safety["classification"] if isinstance(safety, dict) else safety) == (
                "destructive"
            ), (name, kind)
            with pytest.raises(VoyagerError) as exc_protected:
                plan_migrations_offline(root, "neo4j_community", protected=True)
            assert exc_protected.value.code == "MIGRATION_GUARDRAIL_BLOCKED", (name, kind)


def test_plan_keeps_migration_error_for_a_rejected_written_step(tmp_path: Path) -> None:
    body = r"MATCH (n:ZzMigStored) /* x \u002a\u002f DELETE n"
    for kind in ("inline", "raw_file", "standalone"):
        root = tmp_path / f"rejected_written_{kind}"
        root.mkdir()
        _write_raw_migration(root, kind, body)
        for options in (
            {},
            {"allow_destructive": True},
            {"protected": True, "allow_destructive": True},
        ):
            with pytest.raises(VoyagerError) as exc_open:
                plan_migrations_offline(root, "neo4j_community", **options)
            assert exc_open.value.code == "MIGRATION_ERROR", (kind, options)

        with pytest.raises(VoyagerError) as exc_protected:
            plan_migrations_offline(root, "neo4j_community", protected=True)
        assert exc_protected.value.code == "MIGRATION_GUARDRAIL_BLOCKED", kind


def test_plan_never_stores_a_step_without_statements(tmp_path: Path) -> None:
    bodies = [
        r"MATCH (n:ZzMigStored) /* x \u002a\u002f DELETE n",
        r"MATCH (n:ZzMigStored) \u0044ELETE n // note \u000a'",
        r"MATCH (n:ZzMigStored) /* \u002a\u002f\u002f\u002f */ \u0044ELETE n",
        r"MATCH (n:ZzMigStored) RETURN n",
    ]
    options_sets = (
        {},
        {"allow_destructive": True},
        {"protected": True},
        {"protected": True, "allow_destructive": True},
    )
    for index, body in enumerate(bodies):
        for kind in ("inline", "raw_file", "standalone"):
            root = tmp_path / f"no_empty_step_{index}_{kind}"
            root.mkdir()
            _write_raw_migration(root, kind, body)
            for options in options_sets:
                try:
                    plan = plan_migrations_offline(root, "neo4j_community", **options)
                except VoyagerError as err:
                    assert err.code in {
                        "MIGRATION_ERROR",
                        "MIGRATION_GUARDRAIL_BLOCKED",
                    }, (body, kind, options, err.code)
                    if err.code == "MIGRATION_GUARDRAIL_BLOCKED":
                        assert options.get("protected") and not options.get("allow_destructive"), (
                            body,
                            kind,
                            options,
                        )
                    continue
                for revision in plan["revisions"]:
                    for step in revision["steps"]:
                        assert step["statements"], (body, kind, options, step)


def test_engine_target_canonical_and_alias_names(tmp_path: Path) -> None:
    pg_dir = tmp_path / "pg_prio"
    pg_dir.mkdir()
    (pg_dir / "0001_pg.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_pg",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "statements_by_dialect": {
                            "postgres_pgq": ["SELECT 1;"],
                            "postgres19": ["SELECT 19;"],
                        },
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    canonical_plan = plan_migrations_offline(pg_dir, "postgres_pgq")
    alias_plan = plan_migrations_offline(pg_dir, "postgres19")
    assert canonical_plan["engine_target"] == "postgres_pgq"
    assert alias_plan["engine_target"] == "postgres_pgq"
    assert canonical_plan["plan_hash"] == alias_plan["plan_hash"]
    assert canonical_plan["revisions"][0]["steps"][0]["statements"] == ["SELECT 1;"]

    duck_dir = tmp_path / "duck_prio"
    duck_dir.mkdir()
    (duck_dir / "0001_duck.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "id": "0001_duck",
                "parent": None,
                "upgrade": [
                    {
                        "kind": "raw",
                        "statements_by_dialect": {
                            "duck_pgq": ["SELECT 2;"],
                            "duckpgq": ["SELECT 20;"],
                        },
                    }
                ],
                "downgrade": [],
            }
        ),
        encoding="utf-8",
    )
    duck_canonical = plan_migrations_offline(duck_dir, "duck_pgq")
    duck_alias = plan_migrations_offline(duck_dir, "duckpgq")
    assert duck_canonical["engine_target"] == "duck_pgq"
    assert duck_alias["engine_target"] == "duck_pgq"
    assert duck_canonical["plan_hash"] == duck_alias["plan_hash"]
    assert duck_canonical["revisions"][0]["steps"][0]["statements"] == ["SELECT 2;"]


def test_runner_inherits_source_guardrails_and_refuses_loosening(
    tmp_path: Path,
) -> None:
    from types import SimpleNamespace

    from voyager_ogm import MockBridge, Session
    from voyager_ogm.errors import ReadOnlyViolation

    _write_sample_chain(tmp_path)

    ro_sess = Session(MockBridge(), read_only=True)
    ro_sess._native_client = SimpleNamespace(uri="bolt://127.0.0.1:7687", close=lambda: None)  # type: ignore[attr-defined]
    try:
        ro_runner = MigrationRunner(ro_sess, tmp_path)
        assert ro_runner._read_only is True
        with pytest.raises(ReadOnlyViolation):
            MigrationRunner(ro_sess, tmp_path, read_only=False)
        for dry_run in (False, True):
            with pytest.raises(ReadOnlyViolation):
                ro_runner.upgrade(dry_run=dry_run, read_only=False)
            with pytest.raises(ReadOnlyViolation):
                ro_runner.downgrade(dry_run=dry_run, read_only=False)
        with pytest.raises(ReadOnlyViolation):
            ro_runner.upgrade(dry_run=False)
    finally:
        ro_sess.close()

    prot_sess = Session(MockBridge(), protected=True)
    prot_sess._native_client = SimpleNamespace(uri="bolt://127.0.0.1:7687", close=lambda: None)  # type: ignore[attr-defined]
    try:
        prot_runner = MigrationRunner(prot_sess, tmp_path)
        assert prot_runner._protected is True
        with pytest.raises(VoyagerError) as exc_init:
            MigrationRunner(prot_sess, tmp_path, protected=False)
        assert exc_init.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

        with pytest.raises(VoyagerError) as exc_plan:
            prot_runner.plan(protected=False)
        assert exc_plan.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

        for method in (prot_runner.upgrade, prot_runner.downgrade):
            with pytest.raises(VoyagerError) as exc_run:
                method(dry_run=True, protected=False)
            assert exc_run.value.code == "MIGRATION_GUARDRAIL_BLOCKED"
    finally:
        prot_sess.close()


def test_runner_from_profile_refuses_loosening_and_forwards_allow_destructive_steps(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from types import SimpleNamespace

    from voyager_ogm import MockBridge, Session
    from voyager_ogm.errors import ReadOnlyViolation

    _write_sample_chain(tmp_path)
    (tmp_path / "voyager.toml").write_text(
        '[profiles.strict]\nuri = "bolt://127.0.0.1:7687"\nread_only = true\nprotected = true\n',
        encoding="utf-8",
    )

    ro_sess = Session(MockBridge(), read_only=True, protected=True)
    ro_sess._native_client = SimpleNamespace(uri="bolt://127.0.0.1:7687", close=lambda: None)  # type: ignore[attr-defined]
    try:
        with pytest.raises(ReadOnlyViolation):
            MigrationRunner.from_profile("strict", path=tmp_path, source=ro_sess, read_only=False)
        with pytest.raises(VoyagerError) as exc_prot:
            MigrationRunner.from_profile("strict", path=tmp_path, source=ro_sess, protected=False)
        assert exc_prot.value.code == "MIGRATION_GUARDRAIL_BLOCKED"
    finally:
        ro_sess.close()

    runner = MigrationRunner("bolt://127.0.0.1:7687", tmp_path, protected=True)
    for bad in ("missing_colons", "only:two"):
        with pytest.raises(VoyagerError) as exc_bad:
            runner.upgrade(dry_run=True, allow_destructive_steps=[bad])
        assert exc_bad.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

    seen: list[dict[str, object]] = []

    def _fake_apply(uri: str, mig_dir: str, opts_json: str) -> str:
        seen.append(json.loads(opts_json))
        return json.dumps({"applied_revisions": [], "executed_statements": 0})

    monkeypatch.setattr("voyager_ogm.migrations.migrate_apply_json", _fake_apply)
    tokens = ["0001_init:0:0123456789ab", "0001_init:1:fedcba987654"]
    runner.upgrade(dry_run=True, allow_destructive_steps=tokens)
    runner.downgrade(dry_run=True, allow_destructive_steps=tokens)
    assert len(seen) == 2
    assert seen[0]["direction"] == "upgrade"
    assert seen[0]["allow_destructive_steps"] == tokens
    assert seen[1]["direction"] == "downgrade"
    assert seen[1]["allow_destructive_steps"] == tokens


def test_plan_migrations_offline_rejects_combined_a5_carveouts(tmp_path: Path) -> None:
    caution_cases = [
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n:ZzGov) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches RETURN batches",
        ),
        ("neo4j_community", "cypher", "CALL db.awaitIndexes(300)"),
        ("postgres_pgq", "sql", "COMMENT ON TABLE \"Users\" IS 'account table';"),
        ("postgres_pgq", "sql", "REFRESH MATERIALIZED VIEW CONCURRENTLY user_summary;"),
        ("postgres_pgq", "sql", "REINDEX INDEX idx_users_email;"),
        ("postgres_pgq", "sql", 'VACUUM ANALYZE "Users";'),
        ("postgres_pgq", "sql", 'ANALYZE "Users";'),
        ("postgres_pgq", "sql", 'LOCK TABLE "Users" IN SHARE MODE;'),
        ("postgres_pgq", "sql", "SET search_path TO public;"),
        ("postgres_pgq", "sql", "CALL zz_refresh_stats();"),
    ]
    for idx, (target, dialect, stmt) in enumerate(caution_cases):
        case_dir = tmp_path / f"caution_{idx}"
        case_dir.mkdir()
        (case_dir / "0001_caution.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_caution",
                    "parent": None,
                    "upgrade": [{"kind": "raw", "dialect": dialect, "statement": stmt}],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        plan = plan_migrations_offline(case_dir, target, protected=True)
        assert plan["max_safety"] == "caution", (idx, plan)
        assert plan["has_destructive"] is False, (idx, plan)

    destructive_cases = [
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n = {}",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n.p = null",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n += {p: null}",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) REMOVE n.p",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) DELETE n",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) DETACH DELETE n",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches DROP CONSTRAINT c_old IF EXISTS",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches CREATE (n:Tmp)",
        ),
        ("neo4j_community", "cypher", "CALL db.awaitIndexes(300) MATCH (n) SET n = {}"),
        ("postgres_pgq", "sql", 'COMMENT ON TABLE "Users" IS \'ok\'; DROP TABLE "Users";'),
        ("postgres_pgq", "sql", 'REFRESH MATERIALIZED VIEW user_summary; DELETE FROM "Users";'),
        ("postgres_pgq", "sql", 'REINDEX INDEX idx_users_email; TRUNCATE "Users";'),
        ("postgres_pgq", "sql", 'VACUUM "Users"; UPDATE "Users" SET email = NULL;'),
        ("postgres_pgq", "sql", 'ANALYZE "Users" UPDATE "Users" SET email = NULL'),
        ("postgres_pgq", "sql", 'LOCK TABLE "Users" IN SHARE MODE; DELETE FROM "Users";'),
        ("postgres_pgq", "sql", 'SET search_path TO public; DROP TABLE "Users";'),
        ("postgres_pgq", "sql", 'CALL zz_refresh_stats(); UPDATE "Users" SET email = NULL;'),
    ]
    for idx, (target, dialect, stmt) in enumerate(destructive_cases):
        case_dir = tmp_path / f"destr_{idx}"
        case_dir.mkdir()
        (case_dir / "0001_destr.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_destr",
                    "parent": None,
                    "upgrade": [{"kind": "raw", "dialect": dialect, "statement": stmt}],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        plan = plan_migrations_offline(case_dir, target)
        assert plan["max_safety"] == "destructive", (idx, stmt, plan)
        assert plan["has_destructive"] is True, (idx, stmt, plan)
        with pytest.raises(VoyagerError) as exc_prot:
            plan_migrations_offline(case_dir, target, protected=True)
        assert exc_prot.value.code == "MIGRATION_GUARDRAIL_BLOCKED", (idx, stmt)
