"""Regenerate or verify the recorded origin/main outcomes for string extraction.

The snapshot is ``snapshots/string_extractor_main_parity.json``: a readable,
sorted, indented JSON map from parity case name to non-surrogate input kind to
outcome.

Regenerate from a directory containing the origin/main ``voyager_ogm`` package
and its built ``_voyager_rs`` extension:

    uv run --no-sync python packages/python/tests/string_extractor_main_parity_snapshot.py \
        /path/to/origin/main/package

Verify every recorded outcome against that main build:

    uv run --no-sync python packages/python/tests/string_extractor_main_parity_snapshot.py \
        /path/to/origin/main/package --verify
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import sys
from pathlib import Path


def _load_parity_module(test_file: Path):
    spec = importlib.util.spec_from_file_location("string_extractor_main_parity", test_file)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {test_file}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _computed_outcomes(module) -> dict[str, dict[str, list[object]]]:
    outcomes: dict[str, dict[str, list[object]]] = {}
    for name, list_value, fn_call in module.CASES:
        row: dict[str, list[object]] = {}
        for label, raw_value in module.NON_SURROGATE_INPUTS:
            value = (
                list_value
                if (label == "list" and list_value is not None)
                else (["L"] if label == "list" else raw_value)
            )
            row[label] = module._outcome(fn_call, value)
        outcomes[name] = row
    return outcomes


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "base",
        type=Path,
        help="directory containing the origin/main voyager_ogm package",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=Path(__file__).parent / "snapshots" / "string_extractor_main_parity.json",
        help="snapshot file to write or verify",
    )
    parser.add_argument(
        "--verify",
        action="store_true",
        help="compare every recorded outcome with outcomes computed from base",
    )
    args = parser.parse_args()

    base = args.base.resolve()
    if not (base / "voyager_ogm").is_dir():
        parser.error(f"{base} must contain a voyager_ogm package directory")
    sys.path.insert(0, str(base))

    module = _load_parity_module(Path(__file__).with_name("test_string_extractor_main_parity.py"))
    computed = _computed_outcomes(module)
    outcome_count = sum(len(row) for row in computed.values())

    if args.verify:
        recorded = json.loads(args.output.read_text(encoding="utf-8"))
        mismatches = 0
        for name in sorted(set(recorded) | set(computed)):
            recorded_row = recorded.get(name, {})
            computed_row = computed.get(name, {})
            for label in sorted(set(recorded_row) | set(computed_row)):
                if label not in recorded_row or label not in computed_row:
                    mismatches += 1
                    print(f"missing outcome: case={name} input={label}", file=sys.stderr)
                    continue
                if recorded_row[label] != computed_row[label]:
                    mismatches += 1
                    print(
                        f"mismatch: case={name} input={label}\n"
                        f"  recorded={recorded_row[label]!r}\n"
                        f"  computed={computed_row[label]!r}",
                        file=sys.stderr,
                    )
        if mismatches:
            print(
                f"snapshot mismatch: cases={len(computed)} outcomes={outcome_count} "
                f"mismatches={mismatches}",
                file=sys.stderr,
            )
            return 1
        print(f"snapshot verified: cases={len(computed)} outcomes={outcome_count}")
        return 0

    text = json.dumps(computed, sort_keys=True, indent=2, ensure_ascii=False) + "\n"
    args.output.write_text(text, encoding="utf-8")
    print(f"snapshot written: cases={len(computed)} outcomes={outcome_count} -> {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
