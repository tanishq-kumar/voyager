#!/usr/bin/env python3
"""Validate `spec/diagnostics/registry.toml` against Rust and Python definitions.

Checks enforced (see `.context/design-error-codes.md`):
1. TOML schema validity and required non-empty fields:
   `code`, `severity`, `area`, `cause_kind`, `summary`, `why`, `fix`, `engines`, `example`.
2. Symbolic `SCREAMING_SNAKE_CASE` naming only (no numeric IDs such as `VOY0001` or `E1001`).
3. No duplicate codes and no reuse of codes listed in `meta.retired`.
4. 1:1 sync between Rust-scoped registry error codes and `voyager_ogm::ErrorCode::as_str()`.
5. 1:1 sync between registry error/warning codes and Python constants in
   `packages/python/voyager_ogm/errors.py`.
"""

from __future__ import annotations

import argparse
import ast
import re
import sys
import tomllib
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REGISTRY = REPO_ROOT / "spec" / "diagnostics" / "registry.toml"
DEFAULT_RUST_ERRORS = REPO_ROOT / "crates" / "voyager-ogm" / "src" / "error.rs"
DEFAULT_RUST_SCHEMA = REPO_ROOT / "crates" / "voyager-ogm" / "src" / "schema.rs"
DEFAULT_PYTHON_ERRORS = REPO_ROOT / "packages" / "python" / "voyager_ogm" / "errors.py"

VALID_SEVERITIES = frozenset({"error", "warning"})
VALID_AREAS = frozenset({"spec", "query", "schema", "value", "driver", "tx", "bridge", "cli"})
VALID_CAUSE_KINDS = frozenset({"user", "engine", "voyager", "transient"})
REQUIRED_STR_FIELDS = ("code", "severity", "area", "cause_kind", "summary", "why", "fix", "example")

CODE_PATTERN = re.compile(r"^[A-Z][A-Z0-9_]*$")
NUMERIC_ID_PATTERN = re.compile(r"^(?:VOY|E|W)\d{3,}(?:_|$)")
RUST_AS_STR_PATTERN = re.compile(r'Self::[A-Za-z0-9_]+\s*=>\s*"([A-Z][A-Z0-9_]*)"')
RUST_SCHEMA_CODE_PATTERN = re.compile(r'code:\s*"([A-Z][A-Z0-9_]*)"\.to_string\(\)')
RUST_SCHEMA_DIAG_PATTERN = re.compile(
    r'ConformanceDiagnostic\s*\{\s*severity:\s*DiagnosticSeverity::(Error|Warning)\s*,\s*code:\s*"([A-Z][A-Z0-9_]*)"\.to_string\(\)',
    re.DOTALL,
)


def extract_rust_error_codes(rust_path: Path) -> set[str]:
    """Extracts the string codes returned by `ErrorCode::as_str()` in Rust."""
    text = rust_path.read_text(encoding="utf-8")
    match = re.search(
        r"pub fn as_str\(&self\)\s*->\s*&'static str\s*\{(?P<body>.*?)\n\s*\}",
        text,
        re.DOTALL,
    )
    if match is None:
        raise ValueError(f"Could not locate `ErrorCode::as_str` in {rust_path}")
    codes = set(RUST_AS_STR_PATTERN.findall(match.group("body")))
    if not codes:
        raise ValueError(f"No error code arms found in `ErrorCode::as_str` in {rust_path}")
    return codes


def _extract_str_set_from_ast(node: ast.AST) -> set[str] | None:
    """Extracts string literals from a `frozenset({...})` or `{...}` AST expression."""
    if (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id in {"frozenset", "set"}
    ):
        if len(node.args) == 0:
            return set()
        if len(node.args) == 1:
            node = node.args[0]
        else:
            return None
    if isinstance(node, (ast.Set, ast.List, ast.Tuple)):
        values: set[str] = set()
        for elt in node.elts:
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str):
                values.add(elt.value)
            else:
                return None
        return values
    return None


def extract_python_diagnostic_codes(python_path: Path) -> tuple[set[str], set[str]]:
    """Extracts `ERROR_CODES` and `WARNING_CODES` from `voyager_ogm/errors.py` via AST."""
    tree = ast.parse(python_path.read_text(encoding="utf-8"), filename=str(python_path))
    error_codes: set[str] | None = None
    warning_codes: set[str] | None = None

    for stmt in tree.body:
        target_name: str | None = None
        value: ast.AST | None = None
        if isinstance(stmt, ast.Assign) and len(stmt.targets) == 1:
            target = stmt.targets[0]
            if isinstance(target, ast.Name):
                target_name = target.id
                value = stmt.value
        elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
            target_name = stmt.target.id
            value = stmt.value

        if target_name == "ERROR_CODES" and value is not None:
            error_codes = _extract_str_set_from_ast(value)
        elif target_name == "WARNING_CODES" and value is not None:
            warning_codes = _extract_str_set_from_ast(value)

    if error_codes is None:
        raise ValueError(f"Could not extract literal `ERROR_CODES` from {python_path}")
    if warning_codes is None:
        raise ValueError(f"Could not extract literal `WARNING_CODES` from {python_path}")
    return error_codes, warning_codes


def extract_rust_schema_diagnostics(schema_path: Path) -> tuple[set[str], dict[str, set[str]]]:
    """Extracts string diagnostic codes and severities from `crates/voyager-ogm/src/schema.rs`."""
    text = schema_path.read_text(encoding="utf-8")
    codes = set(RUST_SCHEMA_CODE_PATTERN.findall(text))
    if not codes:
        raise ValueError(f"No ConformanceDiagnostic codes found in {schema_path}")
    severities: dict[str, set[str]] = {}
    for raw_sev, code in RUST_SCHEMA_DIAG_PATTERN.findall(text):
        severities.setdefault(code, set()).add(raw_sev.lower())
    return codes, severities


def validate_registry(
    registry_path: Path = DEFAULT_REGISTRY,
    rust_path: Path | None = DEFAULT_RUST_ERRORS,
    python_path: Path | None = DEFAULT_PYTHON_ERRORS,
    schema_path: Path | None = DEFAULT_RUST_SCHEMA,
) -> list[str]:
    """Validates the diagnostics registry and returns a list of error messages."""
    errors: list[str] = []

    if not registry_path.is_file():
        return [f"Registry file not found: {registry_path}"]

    try:
        data: dict[str, Any] = tomllib.loads(registry_path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        return [f"Invalid TOML in {registry_path}: {exc}"]

    meta = data.get("meta")
    if not isinstance(meta, dict):
        errors.append("Missing or invalid [meta] table in registry.toml")
        retired: set[str] = set()
    else:
        if meta.get("version") != 1:
            errors.append(f"Unsupported [meta].version: expected 1, got {meta.get('version')!r}")
        raw_retired = meta.get("retired", [])
        if not isinstance(raw_retired, list) or not all(
            isinstance(item, str) and bool(item.strip()) for item in raw_retired
        ):
            errors.append("[meta].retired must be a list of non-empty code strings")
            retired = set()
        else:
            retired = set(raw_retired)

    entries = data.get("diagnostic")
    if not isinstance(entries, list) or not entries:
        errors.append("Registry must contain at least one [[diagnostic]] entry")
        return errors

    seen_codes: set[str] = set()
    registry_severities: dict[str, str] = {}
    rust_registry_errors: set[str] = set()
    all_registry_errors: set[str] = set()
    all_registry_warnings: set[str] = set()

    for idx, entry in enumerate(entries):
        if not isinstance(entry, dict):
            errors.append(f"[[diagnostic]] #{idx + 1} is not a TOML table")
            continue

        code = entry.get("code")
        label = code if isinstance(code, str) and code else f"entry #{idx + 1}"

        for field_name in REQUIRED_STR_FIELDS:
            val = entry.get(field_name)
            if not isinstance(val, str) or not val.strip():
                errors.append(f"{label}: missing or empty required field '{field_name}'")

        engines = entry.get("engines")
        if (
            not isinstance(engines, list)
            or not engines
            or not all(isinstance(e, str) and bool(e.strip()) for e in engines)
        ):
            errors.append(f"{label}: 'engines' must be a non-empty list of non-empty strings")

        deprecated = entry.get("deprecated", False)
        if not isinstance(deprecated, bool):
            errors.append(f"{label}: optional 'deprecated' field must be a boolean")

        if isinstance(code, str) and code:
            if not CODE_PATTERN.match(code):
                errors.append(f"{label}: code must be SCREAMING_SNAKE_CASE (got {code!r})")
            if NUMERIC_ID_PATTERN.match(code):
                errors.append(f"{label}: numeric ID prefixes are forbidden (got {code!r})")
            if code in seen_codes:
                errors.append(f"{label}: duplicate diagnostic code")
            seen_codes.add(code)
            if code in retired:
                errors.append(f"{label}: retired code name cannot be reused")

        severity = entry.get("severity")
        if isinstance(severity, str) and severity and severity not in VALID_SEVERITIES:
            errors.append(
                f"{label}: invalid severity {severity!r} (expected one of {sorted(VALID_SEVERITIES)})"
            )

        area = entry.get("area")
        if isinstance(area, str) and area and area not in VALID_AREAS:
            errors.append(f"{label}: invalid area {area!r} (expected one of {sorted(VALID_AREAS)})")

        cause_kind = entry.get("cause_kind")
        if isinstance(cause_kind, str) and cause_kind and cause_kind not in VALID_CAUSE_KINDS:
            errors.append(
                f"{label}: invalid cause_kind {cause_kind!r} "
                f"(expected one of {sorted(VALID_CAUSE_KINDS)})"
            )

        rust_flag = entry.get("rust")
        if rust_flag is not None and not isinstance(rust_flag, bool):
            errors.append(f"{label}: optional 'rust' field must be a boolean")

        if isinstance(code, str) and code:
            if isinstance(severity, str) and severity in VALID_SEVERITIES:
                registry_severities[code] = severity
            if severity == "error":
                all_registry_errors.add(code)
                if rust_flag is not False:
                    rust_registry_errors.add(code)
            elif severity == "warning":
                all_registry_warnings.add(code)
                if rust_flag is True:
                    rust_registry_errors.add(code)

    if rust_path is not None:
        try:
            rust_codes = extract_rust_error_codes(rust_path)
        except (OSError, ValueError) as exc:
            errors.append(str(exc))
        else:
            missing_in_registry = sorted(rust_codes - rust_registry_errors)
            missing_in_rust = sorted(rust_registry_errors - rust_codes)
            if missing_in_registry:
                errors.append(
                    "Rust ErrorCode variants missing from registry.toml: "
                    + ", ".join(missing_in_registry)
                )
            if missing_in_rust:
                errors.append(
                    "Registry Rust error codes missing from crates/voyager-ogm/src/error.rs: "
                    + ", ".join(missing_in_rust)
                )

    if python_path is not None:
        try:
            py_errors, py_warnings = extract_python_diagnostic_codes(python_path)
        except (OSError, ValueError, SyntaxError) as exc:
            errors.append(str(exc))
        else:
            missing_py_errors = sorted(all_registry_errors - py_errors)
            extra_py_errors = sorted(py_errors - all_registry_errors)
            if missing_py_errors:
                errors.append(
                    "Registry error codes missing from Python ERROR_CODES: "
                    + ", ".join(missing_py_errors)
                )
            if extra_py_errors:
                errors.append(
                    "Python ERROR_CODES entries not registered in registry.toml: "
                    + ", ".join(extra_py_errors)
                )

            missing_py_warnings = sorted(all_registry_warnings - py_warnings)
            extra_py_warnings = sorted(py_warnings - all_registry_warnings)
            if missing_py_warnings:
                errors.append(
                    "Registry warning codes missing from Python WARNING_CODES: "
                    + ", ".join(missing_py_warnings)
                )
            if extra_py_warnings:
                errors.append(
                    "Python WARNING_CODES entries not registered in registry.toml: "
                    + ", ".join(extra_py_warnings)
                )

    if schema_path is not None:
        try:
            schema_codes, schema_severities = extract_rust_schema_diagnostics(schema_path)
        except (OSError, ValueError) as exc:
            errors.append(str(exc))
        else:
            missing_schema_codes = sorted(schema_codes - seen_codes)
            if missing_schema_codes:
                errors.append(
                    "Rust schema.rs diagnostic codes missing from registry.toml: "
                    + ", ".join(missing_schema_codes)
                )
            for code, emitted_sevs in sorted(schema_severities.items()):
                registered_sev = registry_severities.get(code)
                if registered_sev is None:
                    continue
                for emitted in sorted(emitted_sevs):
                    if emitted != registered_sev:
                        errors.append(
                            f"{code}: schema.rs emits severity {emitted!r}, "
                            f"but registry.toml declares {registered_sev!r}"
                        )

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Validate Voyager diagnostics registry.")
    parser.add_argument("--registry", type=Path, default=DEFAULT_REGISTRY)
    parser.add_argument("--rust", type=Path, default=DEFAULT_RUST_ERRORS)
    parser.add_argument("--python", type=Path, default=DEFAULT_PYTHON_ERRORS)
    parser.add_argument("--schema", type=Path, default=DEFAULT_RUST_SCHEMA)
    args = parser.parse_args(argv)

    errors = validate_registry(args.registry, args.rust, args.python, args.schema)
    if errors:
        for err in errors:
            print(f"[diagnostics-check] ERROR: {err}", file=sys.stderr)
        return 1

    print("[diagnostics-check] OK: registry, Rust ErrorCode, and Python constants are in sync.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
