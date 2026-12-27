"""Full-key looser allowlist behaviour in the governance diff harness."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
from typing import Any

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
SCRIPT = REPO_ROOT / "scripts" / "diff_governance_verdicts.py"


def _load_harness() -> Any:
    spec = importlib.util.spec_from_file_location("diff_governance_verdicts", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _verdict(case_id: str, target: str, surface: str, *, looser: bool) -> dict[str, Any]:
    return {
        "key": f"{case_id}:{target}:{surface}",
        "case_id": case_id,
        "layer": "layer_a",
        "surface": surface,
        "target": target,
        "allowed": looser,
        "strictness_rank": 0 if looser else 5,
        "class": "Read" if looser else "Destructive",
        "contains_mutation": not looser,
        "contains_destructive": not looser,
        "recognized": looser,
        "safety": "safe" if looser else "destructive",
    }


def test_looser_verdict_on_non_listed_target_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    harness = _load_harness()
    listed_key = "case-1:target-a:surface-a"
    monkeypatch.setattr(
        harness,
        "load_expected_deltas",
        lambda *_args: (set(), set(), {listed_key}),
    )
    base = [
        _verdict("case-1", "target-a", "surface-a", looser=False),
        _verdict("case-1", "target-b", "surface-a", looser=False),
    ]
    new = [
        _verdict("case-1", "target-a", "surface-a", looser=True),
        _verdict("case-1", "target-b", "surface-a", looser=True),
    ]
    ok, report = harness.diff_verdict_sets(base, new, Path("unused.json"))
    assert not ok
    assert [item["key"] for item in report["expected_looser"]] == [listed_key]
    assert [item["key"] for item in report["newly_looser"]] == ["case-1:target-b:surface-a"]
    assert report["stale_looser_keys"] == []


def test_unobserved_listed_looser_key_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    harness = _load_harness()
    stale_key = "case-1:target-a:surface-a"
    monkeypatch.setattr(
        harness,
        "load_expected_deltas",
        lambda *_args: (set(), set(), {stale_key}),
    )
    base = [_verdict("case-1", "target-a", "surface-a", looser=False)]
    new = [_verdict("case-1", "target-a", "surface-a", looser=False)]
    ok, report = harness.diff_verdict_sets(base, new, Path("unused.json"))
    assert not ok
    assert report["stale_looser_keys"] == [stale_key]


def test_unobserved_listed_stricter_key_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    harness = _load_harness()
    stale_key = "case-1:target-a:surface-a"
    monkeypatch.setattr(
        harness,
        "load_expected_deltas",
        lambda *_args: ({stale_key}, set(), set()),
    )
    base = [_verdict("case-1", "target-a", "surface-a", looser=False)]
    new = [_verdict("case-1", "target-a", "surface-a", looser=False)]
    ok, report = harness.diff_verdict_sets(base, new, Path("unused.json"))
    assert not ok
    assert report["stale_stricter_keys"] == [stale_key]


def test_case_id_does_not_allow_unlisted_stricter_key(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    harness = _load_harness()
    monkeypatch.setattr(
        harness,
        "load_expected_deltas",
        lambda *_args: (set(), {"case-1"}, set()),
    )
    base = [_verdict("case-1", "target-a", "surface-a", looser=True)]
    new = [_verdict("case-1", "target-a", "surface-a", looser=False)]
    ok, report = harness.diff_verdict_sets(base, new, Path("unused.json"))
    assert not ok
    assert [item["key"] for item in report["unexpected_stricter"]] == ["case-1:target-a:surface-a"]


def test_expected_key_surface_must_be_valid_for_record_surfaces(tmp_path: Path) -> None:
    harness = _load_harness()
    corpus = tmp_path / "corpus"
    corpus.mkdir()
    record = {
        "id": "scratch-pyb-001",
        "kind": "statement",
        "statement": "SELECT 1",
        "targets": ["unknown"],
        "surfaces": ["py_bridge"],
    }
    (corpus / "case.jsonl").write_text(json.dumps(record) + "\n", encoding="utf-8")
    invalid_key = "layer_b|cli_exec|prot_pg|scratch-pyb-001"
    (corpus / "expected_deltas.json").write_text(
        json.dumps({"keys": [invalid_key], "reasons": {"scratch-pyb-001": "test"}}),
        encoding="utf-8",
    )
    with pytest.raises(SystemExit, match="not valid for case"):
        harness.load_expected_deltas(None, corpus)


def test_expected_key_case_id_must_exist_in_loaded_corpora(tmp_path: Path) -> None:
    harness = _load_harness()
    corpus = tmp_path / "corpus"
    corpus.mkdir()
    (corpus / "expected_deltas.json").write_text(
        json.dumps({"keys": ["layer_b|cli_exec|prot_pg|no-such-case"]}),
        encoding="utf-8",
    )
    with pytest.raises(SystemExit, match="not in the loaded corpora"):
        harness.load_expected_deltas(None, corpus)


def test_missing_extra_corpus_dir_fails(tmp_path: Path) -> None:
    harness = _load_harness()
    missing = tmp_path / "missing"
    with pytest.raises(SystemExit, match="Extra corpus directory does not exist"):
        harness.load_expected_deltas(None, missing)
    with pytest.raises(SystemExit, match="Extra corpus directory does not exist"):
        harness.collect_corpus_files(missing)


def test_extra_corpus_jsonl_without_expected_deltas_fails(tmp_path: Path) -> None:
    harness = _load_harness()
    corpus = tmp_path / "corpus"
    corpus.mkdir()
    (corpus / "case.jsonl").write_text("{}\n", encoding="utf-8")
    with pytest.raises(SystemExit, match="no expected_deltas.json"):
        harness.load_expected_deltas(None, corpus)
    with pytest.raises(SystemExit, match="no expected_deltas.json"):
        harness.collect_corpus_files(corpus)
