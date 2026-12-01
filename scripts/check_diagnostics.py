#!/usr/bin/env python3
"""Validate `spec/diagnostics/registry.toml` against Rust and Python definitions.

Checks enforced:
1. TOML schema validity and required non-empty fields:
   `code`, `severity`, `area`, `cause_kind`, `raised_as`, `summary`, `why`, `fix`, `engines`, `example`.
2. Symbolic `SCREAMING_SNAKE_CASE` naming only (no numeric IDs such as `VOY0001` or `E1001`).
3. No duplicate codes and no reuse of codes listed in `meta.retired`.
4. Valid closed sets for `severity`, `area`, `cause_kind`, `raised_as`, and `engines`.
5. 1:1 sync between Rust-scoped registry error codes and `voyager_ogm::ErrorCode::as_str()`,
   plus `cause_kind` sync against `ErrorCode::cause_kind()`.
6. 1:1 sync between registry codes and Python `ERROR_CODES`, `WARNING_CODES`, and `CONFORMANCE_CODES`
   in `packages/python/voyager_ogm/errors.py`.
7. Structural `ConformanceDiagnostic` parsing in `crates/voyager-ogm/src/schema.rs` (field-order
   independent, forbidding dynamic/helper-built `code` expressions) and severity sync.
8. Python AST call-site scan of `emit_warning(...)`, `VoyagerError(..., code=...)`,
   `SchemaValidationError(..., code=...)`, and `wrap_driver_error(..., code=...)`.
9. `UNSUPPORTED_DIALECT` fix text dialect list sync against Rust `SUPPORTED_QUERY_DIALECTS`.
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
DEFAULT_RUST_EMITTERS = REPO_ROOT / "crates" / "voyager-ogm" / "src" / "emitters" / "mod.rs"
DEFAULT_PYTHON_ERRORS = REPO_ROOT / "packages" / "python" / "voyager_ogm" / "errors.py"
DEFAULT_PYTHON_PKG = REPO_ROOT / "packages" / "python" / "voyager_ogm"
DEFAULT_PYO3_LIB = REPO_ROOT / "crates" / "voyager-pyo3" / "src" / "lib.rs"

VALID_SEVERITIES = frozenset({"error", "warning"})
VALID_AREAS = frozenset({"spec", "query", "schema", "value", "driver", "tx", "bridge", "cli"})
VALID_CAUSE_KINDS = frozenset({"user", "engine", "voyager", "transient"})
VALID_RAISED_AS = frozenset({"exception", "report", "warning", "reserved"})
VALID_ENGINES = frozenset(
    {
        "all",
        "neo4j",
        "memgraph",
        "falkordb",
        "age",
        "postgres",
        "redis",
        "valkey",
        "duckdb",
        "relate",
    }
)
REQUIRED_STR_FIELDS = (
    "code",
    "severity",
    "area",
    "cause_kind",
    "raised_as",
    "summary",
    "why",
    "fix",
    "example",
)

CODE_PATTERN = re.compile(r"^[A-Z][A-Z0-9_]*$")
NUMERIC_ID_PATTERN = re.compile(r"^(?:VOY|E|W)\d{3,}(?:_|$)")
RUST_AS_STR_ARM_PATTERN = re.compile(r'Self::([A-Za-z0-9_]+)\s*=>\s*"([A-Z][A-Z0-9_]*)"')
RUST_CAUSE_KIND_ARM_PATTERN = re.compile(
    r'((?:Self::[A-Za-z0-9_]+\s*\|\s*)*Self::[A-Za-z0-9_]+)\s*=>\s*"([a-z]+)"',
    re.DOTALL,
)
RUST_SCHEMA_CODE_LITERAL_PATTERN = re.compile(
    r'^"([A-Z][A-Z0-9_]*)"(?:\s*\.\s*(?:to_string|into)\(\s*\))?$'
)
RUST_SCHEMA_SEV_PATTERN = re.compile(r"^DiagnosticSeverity::(Error|Warning)$")


def _find_matching_brace(text: str, open_idx: int) -> int:
    """Returns the index of the `}` matching `{` at `open_idx`, skipping strings and comments."""
    depth = 0
    i = open_idx
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            end = text.find("*/", i + 2)
            i = n if end == -1 else end + 2
            continue
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    raise ValueError(f"Unclosed '{{' starting at offset {open_idx}")


def _split_top_level_fields(body: str) -> list[tuple[str, str]]:
    """Splits a Rust struct literal body into `(field_name, value_expr)` pairs."""
    parts: list[str] = []
    start = 0
    depth_brace = 0
    depth_paren = 0
    depth_bracket = 0
    i = 0
    n = len(body)
    while i < n:
        ch = body[i]
        if ch == '"':
            i += 1
            while i < n:
                if body[i] == "\\":
                    i += 2
                    continue
                if body[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "/" and i + 1 < n and body[i + 1] == "/":
            nl = body.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and i + 1 < n and body[i + 1] == "*":
            end = text_find = body.find("*/", i + 2)
            _ = text_find
            i = n if end == -1 else end + 2
            continue
        if ch == "{":
            depth_brace += 1
        elif ch == "}":
            depth_brace -= 1
        elif ch == "(":
            depth_paren += 1
        elif ch == ")":
            depth_paren -= 1
        elif ch == "[":
            depth_bracket += 1
        elif ch == "]":
            depth_bracket -= 1
        elif ch == "," and depth_brace == 0 and depth_paren == 0 and depth_bracket == 0:
            segment = body[start:i].strip()
            if segment:
                parts.append(segment)
            start = i + 1
        i += 1
    tail = body[start:].strip()
    if tail:
        parts.append(tail)

    fields: list[tuple[str, str]] = []
    for part in parts:
        colon_idx = part.find(":")
        if colon_idx == -1:
            continue
        name = part[:colon_idx].strip()
        value = part[colon_idx + 1 :].strip()
        fields.append((name, value))
    return fields


def extract_rust_error_info(rust_path: Path) -> tuple[dict[str, str], dict[str, str] | None]:
    """Extracts `(variant -> code)` from `as_str()` and optional `(code -> cause_kind)` from `cause_kind()`."""
    text = rust_path.read_text(encoding="utf-8")
    as_str_match = re.search(r"pub fn as_str\(&self\)\s*->\s*&'static str\s*\{", text)
    if as_str_match is None:
        raise ValueError(f"Could not locate `ErrorCode::as_str` in {rust_path}")
    open_brace = text.find("{", as_str_match.start())
    close_brace = _find_matching_brace(text, open_brace)
    as_str_body = text[open_brace + 1 : close_brace]

    variant_to_code = dict(RUST_AS_STR_ARM_PATTERN.findall(as_str_body))
    if not variant_to_code:
        raise ValueError(f"No error code arms found in `ErrorCode::as_str` in {rust_path}")

    cause_match = re.search(r"pub fn cause_kind\(&self\)\s*->\s*&'static str\s*\{", text)
    if cause_match is None:
        return variant_to_code, None

    c_open = text.find("{", cause_match.start())
    c_close = _find_matching_brace(text, c_open)
    cause_body = text[c_open + 1 : c_close]

    code_to_cause: dict[str, str] = {}
    for variants_expr, cause in RUST_CAUSE_KIND_ARM_PATTERN.findall(cause_body):
        for variant in re.findall(r"Self::([A-Za-z0-9_]+)", variants_expr):
            code = variant_to_code.get(variant)
            if code is not None:
                code_to_cause[code] = cause
    return variant_to_code, code_to_cause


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


def extract_python_diagnostic_codes(
    python_path: Path,
) -> tuple[set[str], set[str], set[str] | None]:
    """Extracts `ERROR_CODES`, `WARNING_CODES`, and optional `CONFORMANCE_CODES` via AST."""
    tree = ast.parse(python_path.read_text(encoding="utf-8"), filename=str(python_path))
    error_codes: set[str] | None = None
    warning_codes: set[str] | None = None
    conformance_codes: set[str] | None = None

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
        elif target_name == "CONFORMANCE_CODES" and value is not None:
            conformance_codes = _extract_str_set_from_ast(value)

    if error_codes is None:
        raise ValueError(f"Could not extract literal `ERROR_CODES` from {python_path}")
    if warning_codes is None:
        raise ValueError(f"Could not extract literal `WARNING_CODES` from {python_path}")
    return error_codes, warning_codes, conformance_codes


def extract_rust_schema_diagnostics(
    schema_path: Path,
) -> tuple[set[str], dict[str, set[str]], list[str]]:
    """Extracts `ConformanceDiagnostic` codes and severities structurally, independent of field order."""
    text = schema_path.read_text(encoding="utf-8")
    codes: set[str] = set()
    severities: dict[str, set[str]] = {}
    parse_errors: list[str] = []
    found_any = False

    for match in re.finditer(r"(?<!struct\s)\bConformanceDiagnostic\s*\{", text):
        found_any = True
        open_idx = text.find("{", match.start())
        close_idx = _find_matching_brace(text, open_idx)
        body = text[open_idx + 1 : close_idx]
        line_no = text.count("\n", 0, match.start()) + 1
        fields = dict(_split_top_level_fields(body))

        raw_code = fields.get("code")
        raw_sev = fields.get("severity")
        if raw_code is None:
            parse_errors.append(
                f"{schema_path.name}:{line_no}: ConformanceDiagnostic construction missing 'code' field"
            )
            continue
        code_match = RUST_SCHEMA_CODE_LITERAL_PATTERN.match(raw_code)
        if code_match is None:
            parse_errors.append(
                f"{schema_path.name}:{line_no}: ConformanceDiagnostic 'code' must be a static "
                f"string literal (not format!/helper), got {raw_code!r}"
            )
            continue
        code = code_match.group(1)
        codes.add(code)

        if raw_sev is None:
            parse_errors.append(
                f"{schema_path.name}:{line_no}: ConformanceDiagnostic for {code} missing 'severity' field"
            )
            continue
        sev_match = RUST_SCHEMA_SEV_PATTERN.match(raw_sev)
        if sev_match is None:
            parse_errors.append(
                f"{schema_path.name}:{line_no}: ConformanceDiagnostic for {code} has non-literal "
                f"severity {raw_sev!r}"
            )
            continue
        severities.setdefault(code, set()).add(sev_match.group(1).lower())

    if not found_any:
        raise ValueError(f"No ConformanceDiagnostic codes found in {schema_path}")
    return codes, severities, parse_errors


def extract_python_callsite_codes(
    python_pkg_dir: Path,
) -> tuple[list[tuple[str, int, str]], list[tuple[str, int, str]], list[str]]:
    """Scans Python package AST for `emit_warning`, `VoyagerError`, `SchemaValidationError`, and `wrap_driver_error` codes."""
    emitted_warnings: list[tuple[str, int, str]] = []
    raised_errors: list[tuple[str, int, str]] = []
    scan_errors: list[str] = []

    py_files = (
        [python_pkg_dir] if python_pkg_dir.is_file() else sorted(python_pkg_dir.rglob("*.py"))
    )
    for py_file in py_files:
        try:
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(py_file))
        except SyntaxError as exc:
            scan_errors.append(f"{py_file}: syntax error during AST scan: {exc}")
            continue
        rel = (
            str(py_file.relative_to(REPO_ROOT))
            if py_file.is_relative_to(REPO_ROOT)
            else str(py_file)
        )

        for node in ast.walk(tree):
            if not isinstance(node, ast.Call):
                continue
            callee_name: str | None = None
            if isinstance(node.func, ast.Name):
                callee_name = node.func.id
            elif isinstance(node.func, ast.Attribute):
                callee_name = node.func.attr

            if callee_name == "emit_warning":
                code_node: ast.AST | None = node.args[0] if node.args else None
                if code_node is None:
                    for kw in node.keywords:
                        if kw.arg == "code":
                            code_node = kw.value
                            break
                if isinstance(code_node, ast.Constant) and isinstance(code_node.value, str):
                    emitted_warnings.append((rel, node.lineno, code_node.value))
                elif code_node is not None and not isinstance(code_node, ast.Name):
                    scan_errors.append(
                        f"{rel}:{node.lineno}: emit_warning() 'code' must be a symbolic string literal"
                    )
            elif callee_name in {"VoyagerError", "SchemaValidationError", "wrap_driver_error"}:
                code_kw: ast.AST | None = None
                for kw in node.keywords:
                    if kw.arg == "code":
                        code_kw = kw.value
                        break
                if isinstance(code_kw, ast.Constant) and isinstance(code_kw.value, str):
                    raised_errors.append((rel, node.lineno, code_kw.value))
                elif callee_name == "SchemaValidationError" and code_kw is None:
                    raised_errors.append((rel, node.lineno, "SCHEMA_VALIDATION_ERROR"))

    return emitted_warnings, raised_errors, scan_errors


def extract_supported_query_dialects(emitters_path: Path) -> list[str]:
    """Extracts `SUPPORTED_QUERY_DIALECTS` from `crates/voyager-ogm/src/emitters/mod.rs`."""
    text = emitters_path.read_text(encoding="utf-8")
    match = re.search(
        r"pub const SUPPORTED_QUERY_DIALECTS:\s*&\[&str\]\s*=\s*&\[(?P<body>.*?)\];",
        text,
        re.DOTALL,
    )
    if match is None:
        raise ValueError(f"Could not locate `SUPPORTED_QUERY_DIALECTS` in {emitters_path}")
    dialects = re.findall(r'"([a-z0-9_]+)"', match.group("body"))
    if not dialects:
        raise ValueError(f"No dialects found in `SUPPORTED_QUERY_DIALECTS` in {emitters_path}")
    return dialects


def extract_pyo3_python_cause_kinds(pyo3_path: Path) -> dict[str, str]:
    """Extracts `PYTHON_ONLY_CAUSE_KINDS` mapping from `crates/voyager-pyo3/src/lib.rs`."""
    text = pyo3_path.read_text(encoding="utf-8")
    match = re.search(
        r"const PYTHON_ONLY_CAUSE_KINDS:\s*&\[(?:\(&str,\s*&str\)|[^;]+)\]\s*=\s*&\[(?P<body>.*?)\];",
        text,
        re.DOTALL,
    )
    if match is None:
        return {}
    return dict(re.findall(r'\("([A-Z][A-Z0-9_]*)"\s*,\s*"([a-z]+)"\)', match.group("body")))


def validate_registry(
    registry_path: Path = DEFAULT_REGISTRY,
    rust_path: Path | None = DEFAULT_RUST_ERRORS,
    python_path: Path | None = DEFAULT_PYTHON_ERRORS,
    schema_path: Path | None = DEFAULT_RUST_SCHEMA,
    python_pkg_dir: Path | None = DEFAULT_PYTHON_PKG,
    emitters_path: Path | None = DEFAULT_RUST_EMITTERS,
    pyo3_path: Path | None = DEFAULT_PYO3_LIB,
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
    registry_cause_kinds: dict[str, str] = {}
    registry_raised_as: dict[str, str] = {}
    registry_fixes: dict[str, str] = {}
    rust_registry_errors: set[str] = set()
    all_registry_errors: set[str] = set()
    all_registry_warnings: set[str] = set()
    all_registry_conformance: set[str] = set()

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
        else:
            invalid_engines = [e for e in engines if e not in VALID_ENGINES]
            if invalid_engines:
                errors.append(
                    f"{label}: invalid engines {invalid_engines!r} "
                    f"(expected subset of {sorted(VALID_ENGINES)})"
                )
            if "all" in engines and len(engines) > 1:
                errors.append(f"{label}: 'engines' cannot combine 'all' with specific engines")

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

        raised_as = entry.get("raised_as")
        if isinstance(raised_as, str) and raised_as:
            if raised_as not in VALID_RAISED_AS:
                errors.append(
                    f"{label}: invalid raised_as {raised_as!r} "
                    f"(expected one of {sorted(VALID_RAISED_AS)})"
                )
            elif severity == "warning" and raised_as not in {"warning", "report"}:
                errors.append(
                    f"{label}: warning severity must use raised_as='warning' or 'report' (got {raised_as!r})"
                )
            elif severity == "error" and raised_as not in {"exception", "report", "reserved"}:
                errors.append(f"{label}: error severity cannot use raised_as={raised_as!r}")

        rust_flag = entry.get("rust")
        if rust_flag is not None and not isinstance(rust_flag, bool):
            errors.append(f"{label}: optional 'rust' field must be a boolean")

        if isinstance(code, str) and code:
            if isinstance(severity, str) and severity in VALID_SEVERITIES:
                registry_severities[code] = severity
            if isinstance(cause_kind, str) and cause_kind in VALID_CAUSE_KINDS:
                registry_cause_kinds[code] = cause_kind
            if isinstance(raised_as, str) and raised_as in VALID_RAISED_AS:
                registry_raised_as[code] = raised_as
            fix_val = entry.get("fix")
            if isinstance(fix_val, str):
                registry_fixes[code] = fix_val

            if raised_as == "report":
                all_registry_conformance.add(code)
            if severity == "error":
                all_registry_errors.add(code)
                if rust_flag is not False:
                    rust_registry_errors.add(code)
            elif severity == "warning":
                if raised_as == "warning":
                    all_registry_warnings.add(code)
                if rust_flag is True:
                    rust_registry_errors.add(code)

    if rust_path is not None:
        try:
            variant_to_code, rust_cause_kinds = extract_rust_error_info(rust_path)
        except (OSError, ValueError) as exc:
            errors.append(str(exc))
        else:
            rust_codes = set(variant_to_code.values())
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
            if rust_cause_kinds is not None:
                for code in sorted(rust_codes & set(registry_cause_kinds)):
                    rust_ck = rust_cause_kinds.get(code)
                    reg_ck = registry_cause_kinds.get(code)
                    if rust_ck is None:
                        errors.append(
                            f"{code}: missing from ErrorCode::cause_kind() in {rust_path.name}"
                        )
                    elif rust_ck != reg_ck:
                        errors.append(
                            f"{code}: ErrorCode::cause_kind() returns {rust_ck!r}, "
                            f"but registry.toml declares {reg_ck!r}"
                        )

    if python_path is not None:
        try:
            py_errors, py_warnings, py_conformance = extract_python_diagnostic_codes(python_path)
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

            if py_conformance is None and all_registry_conformance:
                errors.append(
                    "Registry defines report-only codes, but Python CONFORMANCE_CODES is missing"
                )
            elif py_conformance is not None:
                missing_py_conf = sorted(all_registry_conformance - py_conformance)
                extra_py_conf = sorted(py_conformance - all_registry_conformance)
                if missing_py_conf:
                    errors.append(
                        "Registry report codes missing from Python CONFORMANCE_CODES: "
                        + ", ".join(missing_py_conf)
                    )
                if extra_py_conf:
                    errors.append(
                        "Python CONFORMANCE_CODES entries not marked raised_as='report' in registry.toml: "
                        + ", ".join(extra_py_conf)
                    )

    if schema_path is not None:
        try:
            schema_codes, schema_severities, schema_parse_errors = extract_rust_schema_diagnostics(
                schema_path
            )
        except (OSError, ValueError) as exc:
            errors.append(str(exc))
        else:
            errors.extend(schema_parse_errors)
            missing_schema_codes = sorted(schema_codes - seen_codes)
            if missing_schema_codes:
                errors.append(
                    "Rust schema.rs diagnostic codes missing from registry.toml: "
                    + ", ".join(missing_schema_codes)
                )
            for code in sorted(schema_codes & set(registry_raised_as)):
                if registry_raised_as[code] != "report":
                    errors.append(
                        f"{code}: emitted via ConformanceDiagnostic in schema.rs, "
                        f"so registry.toml must declare raised_as='report' (got {registry_raised_as[code]!r})"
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

    if python_pkg_dir is not None and python_pkg_dir.exists():
        emitted_warnings, raised_errors, scan_errors = extract_python_callsite_codes(python_pkg_dir)
        errors.extend(scan_errors)
        for rel, line_no, code in emitted_warnings:
            if code not in all_registry_warnings:
                errors.append(
                    f"{rel}:{line_no}: emit_warning({code!r}) is not registered as a Python warning "
                    "(severity='warning', raised_as='warning') in registry.toml"
                )
        for rel, line_no, code in raised_errors:
            if code not in all_registry_errors:
                errors.append(
                    f"{rel}:{line_no}: raised error code {code!r} is not registered as an error "
                    "in registry.toml"
                )
            elif registry_raised_as.get(code) == "report":
                errors.append(
                    f"{rel}:{line_no}: raised error code {code!r} is marked raised_as='report' in registry.toml"
                )

    if emitters_path is not None and emitters_path.is_file():
        try:
            dialects = extract_supported_query_dialects(emitters_path)
        except (OSError, ValueError) as exc:
            errors.append(str(exc))
        else:
            expected_dialect_list = ", ".join(dialects)
            fix_text = registry_fixes.get("UNSUPPORTED_DIALECT", "")
            if expected_dialect_list not in fix_text:
                errors.append(
                    f"UNSUPPORTED_DIALECT fix text does not match Rust SUPPORTED_QUERY_DIALECTS "
                    f"({expected_dialect_list!r})"
                )

    if pyo3_path is not None and pyo3_path.is_file():
        pyo3_causes = extract_pyo3_python_cause_kinds(pyo3_path)
        for code, pyo3_ck in sorted(pyo3_causes.items()):
            reg_ck = registry_cause_kinds.get(code)
            if reg_ck is None:
                errors.append(
                    f"{code}: listed in PYTHON_ONLY_CAUSE_KINDS in {pyo3_path.name} but missing from registry.toml"
                )
            elif pyo3_ck != reg_ck:
                errors.append(
                    f"{code}: PYTHON_ONLY_CAUSE_KINDS has {pyo3_ck!r}, but registry.toml declares {reg_ck!r}"
                )

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Validate Voyager diagnostics registry.")
    parser.add_argument("--registry", type=Path, default=DEFAULT_REGISTRY)
    parser.add_argument("--rust", type=Path, default=DEFAULT_RUST_ERRORS)
    parser.add_argument("--python", type=Path, default=DEFAULT_PYTHON_ERRORS)
    parser.add_argument("--schema", type=Path, default=DEFAULT_RUST_SCHEMA)
    parser.add_argument("--python-pkg", type=Path, default=DEFAULT_PYTHON_PKG)
    parser.add_argument("--emitters", type=Path, default=DEFAULT_RUST_EMITTERS)
    parser.add_argument("--pyo3", type=Path, default=DEFAULT_PYO3_LIB)
    args = parser.parse_args(argv)

    errors = validate_registry(
        args.registry,
        args.rust,
        args.python,
        args.schema,
        python_pkg_dir=args.python_pkg,
        emitters_path=args.emitters,
        pyo3_path=args.pyo3,
    )
    if errors:
        for err in errors:
            print(f"[diagnostics-check] ERROR: {err}", file=sys.stderr)
        return 1

    print("[diagnostics-check] OK: registry, Rust ErrorCode, and Python constants are in sync.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
