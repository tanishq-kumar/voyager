"""Unit tests for opt-in project configuration, precedence, redaction, and SDK integration (#492)."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest
import voyager_ogm
from voyager_ogm import (
    AsyncSession,
    MigrationRunner,
    MockBridge,
    Query,
    ReadOnlyViolation,
    Session,
    VoyagerError,
    load_project_config,
)


def _write_sample_chain(root: Path) -> None:
    rev1 = {
        "schema_version": 1,
        "id": "0001_init",
        "parent": None,
        "upgrade": [
            {
                "kind": "create_node",
                "name": "ZzCfg492Node",
                "labels": ["ZzCfg492Node"],
                "properties": {"uid": {"type": "STRING", "unique": True}},
            }
        ],
        "downgrade": [
            {
                "kind": "drop_node",
                "name": "ZzCfg492Node",
                "labels": ["ZzCfg492Node"],
                "properties": {"uid": {"type": "STRING", "unique": True}},
            }
        ],
    }
    (root / "0001_init.json").write_text(json.dumps(rev1, indent=2) + "\n", encoding="utf-8")


def test_config_symbols_exported_in_all() -> None:
    for name in ("load_project_config", "MigrationRunner"):
        assert name in voyager_ogm.__all__
        assert hasattr(voyager_ogm, name)
    assert "Migrator" not in voyager_ogm.__all__
    assert not hasattr(voyager_ogm, "Migrator")


def test_load_project_config_precedence_and_redaction(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    user_cfg_dir = home / ".config" / "voyager"
    user_cfg_dir.mkdir(parents=True)
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)
    for var in (
        "VOYAGER_PROFILE",
        "VOYAGER_URI",
        "VOYAGER_DIALECT",
        "VOYAGER_OPTIMIZE",
        "NO_COLOR",
    ):
        monkeypatch.delenv(var, raising=False)

    repo = tmp_path / "repo"
    nested = repo / "app" / "sub"
    nested.mkdir(parents=True)
    subprocess.run(["git", "init", "-q"], cwd=repo, check=True)

    (user_cfg_dir / "config.toml").write_text(
        '[defaults]\nlimit = 300\ndialect = "age"\n\n[profiles.dev]\nusername = "user_name"\n',
        encoding="utf-8",
    )
    (repo / "voyager.toml").write_text(
        '[project]\nname = "demo"\ndefault_profile = "dev"\n\n'
        '[defaults]\nlimit = 200\ndialect = "falkordb"\n\n'
        '[profiles.dev]\nuri = "bolt://proj-host:7687"\nprotected = true\n',
        encoding="utf-8",
    )
    (repo / ".voyager.local.toml").write_text(
        "[defaults]\nlimit = 50\n\n"
        '[profiles.dev]\nuri = "bolt://local-user:local_secret@127.0.0.1:7687?token=tok_secret"\n'
        'password = "plain_local_secret"\n',
        encoding="utf-8",
    )

    cfg = load_project_config(nested)
    assert cfg["defaults"]["limit"] == 50
    assert cfg["defaults"]["dialect"] == "falkordb"
    assert cfg["active_profile"] == "dev"
    assert cfg["effective"]["username"] == "user_name"
    assert cfg["effective"]["uri"] == "bolt://local-user:***@127.0.0.1:7687?token=***"
    assert cfg["effective"]["password"] == "***"
    assert cfg["profiles"]["dev"]["password"] == "***"
    assert cfg["effective"]["protected"] is True
    assert "local_secret" not in json.dumps(cfg)
    assert "plain_local_secret" not in json.dumps(cfg)

    monkeypatch.setenv("VOYAGER_DIALECT", "sql_pgq")
    monkeypatch.setenv("VOYAGER_OPTIMIZE", "aggressive")
    monkeypatch.setenv("NO_COLOR", "1")
    cfg_env = load_project_config(nested)
    assert cfg_env["effective"]["dialect"] == "sql_pgq"
    assert cfg_env["effective"]["optimization_level"] == "aggressive"
    assert cfg_env["ui"]["color"] is False


def test_pyproject_fallback_conflict_and_plaintext_password_rejection(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)

    py_only = tmp_path / "py_only"
    py_only.mkdir()
    (py_only / "pyproject.toml").write_text(
        '[project]\nname = "app"\n\n[tool.voyager.defaults]\ndialect = "iso_gql"\nlimit = 77\n',
        encoding="utf-8",
    )
    cfg = load_project_config(py_only)
    assert cfg["defaults"]["dialect"] == "iso_gql"
    assert cfg["defaults"]["limit"] == 77

    # Conflict when both voyager.toml and pyproject.toml [tool.voyager] exist.
    (py_only / "voyager.toml").write_text('[defaults]\ndialect = "cypher"\n', encoding="utf-8")
    with pytest.raises(VoyagerError) as exc_conflict:
        load_project_config(py_only)
    assert exc_conflict.value.code == "CONFIG_ERROR"

    # Plaintext password rejected in voyager.toml.
    pw_dir = tmp_path / "pw_dir"
    pw_dir.mkdir()
    (pw_dir / "voyager.toml").write_text(
        '[profiles.dev]\nuri = "bolt://localhost:7687"\nusername = "neo4j"\npassword = "bad"\n',
        encoding="utf-8",
    )
    with pytest.raises(VoyagerError) as exc_pw:
        load_project_config(pw_dir)
    assert exc_pw.value.code == "CONFIG_ERROR"


def test_from_profile_signatures_are_unified_and_from_project_removed() -> None:
    import inspect

    for cls in (Session, AsyncSession, MigrationRunner):
        assert not hasattr(cls, "from_project")
        params = list(inspect.signature(cls.from_profile).parameters.values())
        assert [param.name for param in params[:3]] == ["profile", "path", "env_file"]
        assert params[0].kind is inspect.Parameter.POSITIONAL_OR_KEYWORD
        assert params[1].kind is inspect.Parameter.KEYWORD_ONLY
        assert params[2].kind is inspect.Parameter.KEYWORD_ONLY


def test_migrator_from_profile_and_session_from_profile_opt_in_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)
    for var in ("VOYAGER_PROFILE", "VOYAGER_URI", "VOYAGER_DIALECT", "VOYAGER_OPTIMIZE"):
        monkeypatch.delenv(var, raising=False)

    mig_dir = tmp_path / "custom_migrations"
    mig_dir.mkdir()
    _write_sample_chain(mig_dir)

    env_file = tmp_path / "secrets.env"
    env_file.write_text("VOYAGER_TEST_DB_PASSWORD=env_file_secret\n", encoding="utf-8")

    (tmp_path / "voyager.toml").write_text(
        '[project]\ndefault_profile = "local"\n\n'
        '[migrations]\ndirectory = "custom_migrations"\nsum_file = "custom.sum"\n\n'
        '[defaults]\ndialect = "age"\noptimize = false\nlimit = 12\n\n'
        '[profiles.local]\nuri = "mock://localhost"\nusername = "tester"\npassword_env = "VOYAGER_TEST_DB_PASSWORD"\n'
        'dialect = "falkordb"\ngraph_name = "zz_cfg492_graph"\ndatabase = "custom_db"\n'
        "protected = true\nallow_destructive = false\n",
        encoding="utf-8",
    )

    # Zero-config SDK remains completely untouched by voyager.toml in cwd.
    monkeypatch.chdir(tmp_path)
    zero_session = Session()
    assert zero_session.dialect == "cypher"
    assert zero_session.optimize_enabled is True
    mock_session = Session(MockBridge())
    assert mock_session.dialect == "cypher"

    # Opt-in Session.from_profile and AsyncSession.from_profile apply profile + env_file.
    prof_session = Session.from_profile("local", path=tmp_path, env_file=env_file)
    assert prof_session.dialect == "falkordb"
    assert prof_session.optimize_enabled is False
    assert prof_session.graph_name == "zz_cfg492_graph"
    assert prof_session._default_database == "custom_db"
    assert prof_session.protected is True
    assert prof_session.allow_destructive is False
    prof_session.close()

    async_prof_session = AsyncSession.from_profile("local", path=tmp_path, env_file=env_file)
    assert async_prof_session.dialect == "falkordb"
    assert async_prof_session.graph_name == "zz_cfg492_graph"
    assert async_prof_session.protected is True

    # Opt-in MigrationRunner.from_profile wires directory, custom sum_file, and profile guardrails.
    runner = MigrationRunner.from_profile(
        "local",
        path=tmp_path,
        env_file=env_file,
        source="bolt://127.0.0.1:7687",
    )
    assert runner.migrations_dir == str(mig_dir)
    val_res = runner.validate(write_sum=True, check_db=False)
    assert val_res["valid"] is True
    assert (tmp_path / "custom.sum").is_file()
    assert not (mig_dir / "voyager.sum").exists()
    assert runner._protected is True
    assert runner._allow_destructive is False


def test_from_profile_with_source_skips_missing_credentials_and_session_enforces_read_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)
    monkeypatch.delenv("VOYAGER_UNSET_PASSWORD", raising=False)

    mig_dir = tmp_path / "migrations"
    mig_dir.mkdir()
    _write_sample_chain(mig_dir)

    (tmp_path / "voyager.toml").write_text(
        '[profiles.ro]\nuri = "mock://localhost"\nusername = "u"\npassword_env = "VOYAGER_UNSET_PASSWORD"\nread_only = true\n',
        encoding="utf-8",
    )

    # Finding #12: supplying `source=` must NOT fail on unset profile `password_env`.
    runner = MigrationRunner.from_profile(
        "ro",
        path=tmp_path,
        source="bolt://127.0.0.1:7687",
    )
    assert runner._read_only is True

    # The profile `read_only` flag is enforced by the session (no warning-only fallback).
    env_file = tmp_path / "ok.env"
    env_file.write_text("VOYAGER_UNSET_PASSWORD=secret\n", encoding="utf-8")
    sess = Session.from_profile("ro", path=tmp_path, env_file=env_file)
    try:
        assert sess.read_only is True
        with pytest.raises(ReadOnlyViolation):
            sess.execute(Query.create().node(labels=["Person"], variable="p"))
    finally:
        sess.close()


def test_load_project_config_preserves_uri_with_at_in_query_or_path_and_no_userinfo(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)

    for uri in (
        "bolt://127.0.0.1:7687/db?contact=ops@example.com",
        "bolt://127.0.0.1:7687/db/team@prod",
    ):
        (tmp_path / "voyager.toml").write_text(
            f'[profiles.at_test]\nuri = "{uri}"\n',
            encoding="utf-8",
        )
        cfg = load_project_config(tmp_path, profile="at_test")
        assert cfg["effective"]["uri"] == uri
