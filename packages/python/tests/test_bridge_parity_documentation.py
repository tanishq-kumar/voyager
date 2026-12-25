"""Bridge parity notes name the official clients, not the native backend."""

from __future__ import annotations

from pathlib import Path

from voyager_ogm.bridges.postgres import _encode_pg_parameter

REPO_ROOT = Path(__file__).resolve().parents[3]
CHANGELOG = REPO_ROOT / "CHANGELOG.md"


def test_bridge_json_and_duration_notes_claim_official_client_parity() -> None:
    doc = _encode_pg_parameter.__doc__ or ""
    assert "matches psycopg" in doc
    assert "native driver and psycopg" not in doc

    changelog = CHANGELOG.read_text(encoding="utf-8").splitlines()
    pg_bullet = next(
        line
        for line in changelog
        if line.startswith("- **PostgreSQL bridge honors explicit `::json`/`::jsonb` casts")
    )
    assert "psycopg" in pg_bullet
    assert "native backend" not in pg_bullet

    duration_bullet = next(
        line
        for line in changelog
        if line.startswith(
            "- **FalkorDB bridge keeps calendar months in `relativedelta` durations**"
        )
    )
    assert "official FalkorDB client" in duration_bullet
    assert "native backend" not in duration_bullet
