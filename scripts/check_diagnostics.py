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
DEFAULT_CRATES_DIR = REPO_ROOT / "crates"
DEFAULT_RUST_ERRORS = REPO_ROOT / "crates" / "voyager-ogm" / "src" / "error.rs"
DEFAULT_RUST_SCHEMA = REPO_ROOT / "crates" / "voyager-ogm" / "src" / "schema.rs"
DEFAULT_RUST_EMITTERS = REPO_ROOT / "crates" / "voyager-ogm" / "src" / "emitters" / "mod.rs"
DEFAULT_PYTHON_ERRORS = REPO_ROOT / "packages" / "python" / "voyager_ogm" / "errors.py"
DEFAULT_PYTHON_PKG = REPO_ROOT / "packages" / "python" / "voyager_ogm"
DEFAULT_PYO3_LIB = REPO_ROOT / "crates" / "voyager-pyo3" / "src" / "lib.rs"
_UNSET: Any = object()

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


def _advance_rust_literal_or_comment(text: str, i: int) -> int | None:
    """If `text[i:]` starts a Rust comment, string, raw string, or char literal, returns end index."""
    n = len(text)
    ch = text[i]

    # Line comment `//...`
    if ch == "/" and i + 1 < n and text[i + 1] == "/":
        nl = text.find("\n", i + 2)
        return n if nl == -1 else nl + 1

    # Block comment `/* ... */` (supports Rust nested block comments)
    if ch == "/" and i + 1 < n and text[i + 1] == "*":
        depth = 1
        j = i + 2
        while j < n - 1 and depth > 0:
            if text[j] == "/" and text[j + 1] == "*":
                depth += 1
                j += 2
            elif text[j] == "*" and text[j + 1] == "/":
                depth -= 1
                j += 2
            else:
                j += 1
        return j if depth == 0 else n

    # Raw strings: r"...", r#"..."#, br"...", br#"..."#, cr"...", cr#"..."#
    raw_start = None
    if ch == "r" and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
        raw_start = i + 1
    elif (
        ch in ("b", "c")
        and i + 1 < n
        and text[i + 1] == "r"
        and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
    ):
        raw_start = i + 2
    if raw_start is not None:
        j = raw_start
        while j < n and text[j] == "#":
            j += 1
        if j < n and text[j] == '"':
            hashes = j - raw_start
            j += 1
            closing = '"' + ("#" * hashes)
            end = text.find(closing, j)
            return n if end == -1 else end + len(closing)

    # Normal / byte / C string literals: "...", b"...", c"..."
    str_quote_idx = None
    if ch == '"':
        str_quote_idx = i
    elif (
        ch in ("b", "c")
        and i + 1 < n
        and text[i + 1] == '"'
        and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
    ):
        str_quote_idx = i + 1
    if str_quote_idx is not None:
        j = str_quote_idx + 1
        while j < n:
            if text[j] == "\\":
                j += 2
                continue
            if text[j] == '"':
                return j + 1
            j += 1
        return n

    # Char / byte-char literals `'x'`, `'\''`, `'\u{...}'`, `b'x'` (distinguish from `'a` lifetimes)
    char_quote_idx = None
    if ch == "'":
        char_quote_idx = i
    elif (
        ch == "b"
        and i + 1 < n
        and text[i + 1] == "'"
        and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
    ):
        char_quote_idx = i + 1
    if char_quote_idx is not None:
        if char_quote_idx + 1 < n and text[char_quote_idx + 1] == "\\":
            j = char_quote_idx + 2
            if j < n:
                j += 1
            while j < n and j - char_quote_idx <= 16:
                if text[j] in ("\n", "\r"):
                    break
                if text[j] == "'":
                    return j + 1
                j += 1
        elif (
            char_quote_idx + 2 < n
            and text[char_quote_idx + 1] not in ("'", "\n", "\r")
            and text[char_quote_idx + 2] == "'"
        ):
            return char_quote_idx + 3

    return None


def _strip_rust_non_code(text: str) -> str:
    """Replaces Rust comments and string/char literals with spaces, preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        next_i = _advance_rust_literal_or_comment(text, i)
        if next_i is not None:
            for ch in text[i:next_i]:
                out.append("\n" if ch == "\n" else " ")
            i = next_i
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def _find_matching_brace(text: str, open_idx: int) -> int:
    """Returns the index of the `}` matching `{` at `open_idx`, skipping literals and comments."""
    depth = 0
    i = open_idx
    n = len(text)
    while i < n:
        next_i = _advance_rust_literal_or_comment(text, i)
        if next_i is not None:
            i = next_i
            continue
        ch = text[i]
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
        next_i = _advance_rust_literal_or_comment(body, i)
        if next_i is not None:
            i = next_i
            continue
        ch = body[i]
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


def extract_rust_error_info(
    rust_path: Path,
) -> tuple[dict[str, str], dict[str, str] | None, list[str] | None]:
    """Extracts `(variant -> code)`, optional `(code -> cause_kind)`, and optional `ALL` variants."""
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

    all_match = re.search(
        r"pub const ALL:\s*&(?:'static\s+)?\[ErrorCode\]\s*=\s*&\[(?P<body>.*?)\];",
        text,
        re.DOTALL,
    )
    all_variants: list[str] | None = None
    if all_match is not None:
        all_variants = re.findall(r"Self::([A-Za-z0-9_]+)", all_match.group("body"))

    cause_match = re.search(r"pub fn cause_kind\(&self\)\s*->\s*&'static str\s*\{", text)
    if cause_match is None:
        return variant_to_code, None, all_variants

    c_open = text.find("{", cause_match.start())
    c_close = _find_matching_brace(text, c_open)
    cause_body = text[c_open + 1 : c_close]

    code_to_cause: dict[str, str] = {}
    for variants_expr, cause in RUST_CAUSE_KIND_ARM_PATTERN.findall(cause_body):
        for variant in re.findall(r"Self::([A-Za-z0-9_]+)", variants_expr):
            code = variant_to_code.get(variant)
            if code is not None:
                code_to_cause[code] = cause
    return variant_to_code, code_to_cause, all_variants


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

    stripped = _strip_rust_non_code(text)
    for helper_match in re.finditer(
        r"\bConformanceDiagnostic::([A-Za-z_][A-Za-z0-9_]*)\s*\(", stripped
    ):
        line_no = text.count("\n", 0, helper_match.start()) + 1
        parse_errors.append(
            f"{schema_path.name}:{line_no}: ConformanceDiagnostic::{helper_match.group(1)}() "
            "helper call is forbidden; construct ConformanceDiagnostic { ... } with a static string literal 'code'"
        )

    for match in re.finditer(r"\bConformanceDiagnostic\s*\{", stripped):
        prefix = stripped[: match.start()].rstrip()
        if re.search(r"(?:->|\bstruct|\bimpl|\btrait)\s*$", prefix):
            continue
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

    if not found_any and not parse_errors:
        raise ValueError(f"No ConformanceDiagnostic codes found in {schema_path}")
    return codes, severities, parse_errors


_BASE_WARNING_CLASSES = frozenset(
    {
        "VoyagerWarning",
        "VoyagerValueWarning",
        "VoyagerSchemaWarning",
        "VoyagerQueryWarning",
        "VoyagerDriverWarning",
        "VoyagerTxWarning",
    }
)
_NON_VOYAGER_STD_WARNINGS = frozenset(
    {
        "Warning",
        "UserWarning",
        "DeprecationWarning",
        "PendingDeprecationWarning",
        "SyntaxWarning",
        "RuntimeWarning",
        "FutureWarning",
        "ImportWarning",
        "UnicodeWarning",
        "EncodingWarning",
        "BytesWarning",
        "ResourceWarning",
    }
)
_BASE_ERROR_CTORS = frozenset(
    {
        "VoyagerError",
        "SchemaValidationError",
        "FieldConstraintError",
        "VoyagerTransactionError",
        "VoyagerInputValueError",
        "wrap_driver_error",
    }
)


def _strip_rust_cfg_test_blocks(text: str) -> str:
    """Removes `#[cfg(test)]` items (such as `mod tests { ... }`) from Rust source."""
    out_parts: list[str] = []
    pos = 0
    for match in re.finditer(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]", text):
        if match.start() < pos:
            continue
        out_parts.append(text[pos : match.start()])
        brace_idx = text.find("{", match.end())
        semi_idx = text.find(";", match.end())
        if brace_idx != -1 and (semi_idx == -1 or brace_idx < semi_idx):
            close_idx = _find_matching_brace(text, brace_idx)
            pos = close_idx + 1
        elif semi_idx != -1:
            pos = semi_idx + 1
        else:
            pos = match.end()
    out_parts.append(text[pos:])
    return "".join(out_parts)


def extract_rust_raised_codes(
    crates_dir: Path,
    variant_to_code: dict[str, str],
) -> set[str]:
    """Scans non-test Rust crate sources for raised/returned `ErrorCode` sites."""
    raised: set[str] = set()
    core_err_path = crates_dir / "voyager-ogm" / "src" / "error.rs"
    net_err_path = crates_dir / "voyager-drivers" / "src" / "error.rs"

    core_variant_map: dict[str, str] = {}
    if core_err_path.is_file():
        core_text = _strip_rust_cfg_test_blocks(core_err_path.read_text(encoding="utf-8"))
        code_fn = re.search(r"pub fn code\(&self\)\s*->\s*ErrorCode\s*\{", core_text)
        if code_fn is not None:
            open_b = core_text.find("{", code_fn.start())
            close_b = _find_matching_brace(core_text, open_b)
            body = core_text[open_b + 1 : close_b]
            for err_var, code_var in re.findall(
                r"Self::([A-Za-z0-9_]+)(?:\([^)]*\)|\{\s*\.\.\s*\})?\s*=>\s*ErrorCode::([A-Za-z0-9_]+)",
                body,
            ):
                if code_var in variant_to_code:
                    core_variant_map[err_var] = variant_to_code[code_var]
        if "#[from] std::io::Error" in core_text and "IoError" in core_variant_map:
            raised.add(core_variant_map["IoError"])

    net_variant_map: dict[str, set[str]] = {}
    if net_err_path.is_file():
        net_text = _strip_rust_cfg_test_blocks(net_err_path.read_text(encoding="utf-8"))
        code_fn = re.search(
            r"pub fn code\(&self\)\s*->\s*(?:voyager_ogm::)?ErrorCode\s*\{",
            net_text,
        )
        if code_fn is not None:
            open_b = net_text.find("{", code_fn.start())
            close_b = _find_matching_brace(net_text, open_b)
            body = net_text[open_b + 1 : close_b]
            arm_matches = list(re.finditer(r"\bSelf::([A-Za-z0-9_]+)\s*(?:\([^)]*\))?\s*=>", body))
            for idx, m in enumerate(arm_matches):
                net_var = m.group(1)
                end_pos = arm_matches[idx + 1].start() if idx + 1 < len(arm_matches) else len(body)
                arm_body = body[m.end() : end_pos]
                mapped = {
                    variant_to_code[cv]
                    for cv in re.findall(r"(?:voyager_ogm::)?ErrorCode::([A-Za-z0-9_]+)", arm_body)
                    if cv in variant_to_code
                }
                if mapped:
                    net_variant_map[net_var] = mapped
        if "#[from] std::io::Error" in net_text and "IoError" in net_variant_map:
            raised.update(net_variant_map["IoError"])
        if "#[from] arrow_schema::ArrowError" in net_text and "ArrowError" in net_variant_map:
            raised.update(net_variant_map["ArrowError"])

    src_files: list[Path] = []
    for pkg_dir in sorted(crates_dir.iterdir()):
        src_dir = pkg_dir / "src"
        if src_dir.is_dir():
            src_files.extend(sorted(src_dir.rglob("*.rs")))

    for rs_file in src_files:
        if rs_file == core_err_path or rs_file == net_err_path:
            continue
        raw = rs_file.read_text(encoding="utf-8")
        cleaned = _strip_rust_non_code(_strip_rust_cfg_test_blocks(raw))

        for match in re.finditer(r"\bError::([A-Z][A-Za-z0-9_]*)\b", cleaned):
            prefix = cleaned[max(0, match.start() - 12) : match.start()]
            if prefix.endswith(("Net", "Code", "Arrow", "Spec")):
                continue
            code = core_variant_map.get(match.group(1))
            if code is not None:
                raised.add(code)

        for match in re.finditer(r"\bNetError::([A-Z][A-Za-z0-9_]*)\b", cleaned):
            codes = net_variant_map.get(match.group(1))
            if codes:
                raised.update(codes)

        for match in re.finditer(r"\bErrorCode::([A-Z][A-Za-z0-9_]*)\b", cleaned):
            code = variant_to_code.get(match.group(1))
            if code is not None:
                raised.add(code)

    return raised


def _resolve_warning_category(
    cat_node: ast.AST | None,
    warning_classes: set[str],
) -> bool:
    """Returns True if `cat_node` names a `VoyagerWarning` class or subclass."""
    if isinstance(cat_node, ast.Name):
        return cat_node.id in warning_classes
    if isinstance(cat_node, ast.Attribute):
        return cat_node.attr in warning_classes
    return False


def _is_known_std_warning_category(cat_node: ast.AST | None) -> bool:
    """Returns True if `cat_node` directly names a non-Voyager stdlib warning class."""
    return isinstance(cat_node, ast.Name) and cat_node.id in _NON_VOYAGER_STD_WARNINGS


def _module_name_for_file(py_file: Path, root: Path) -> tuple[str, bool]:
    """Returns `(dotted_module_name, is_pkg_init)` relative to `root`."""
    if root.is_file():
        return (py_file.stem, False)
    rel_parts = list(py_file.relative_to(root).with_suffix("").parts)
    is_pkg_init = bool(rel_parts and rel_parts[-1] == "__init__")
    if is_pkg_init:
        rel_parts.pop()
    return (".".join(rel_parts), is_pkg_init)


def _resolve_import_from_module(
    current_mod: str, is_pkg_init: bool, module: str | None, level: int
) -> str:
    """Resolves a static `from ... import ...` target module name."""
    if level == 0:
        return module or ""
    base_parts = current_mod.split(".") if current_mod else []
    if not is_pkg_init and base_parts:
        base_parts = base_parts[:-1]
    pop_count = max(0, level - 1)
    if pop_count:
        base_parts = base_parts[:-pop_count] if pop_count < len(base_parts) else []
    if module:
        base_parts.extend(module.split("."))
    return ".".join(base_parts)


def _record_alias_or_const(
    target_name: str,
    value_node: ast.AST,
    *,
    consts: dict[str, str],
    emit_warning_names: set[str],
    error_ctor_names: set[str],
    error_ctor_aliases: dict[str, str],
    warning_classes: set[str],
    warn_names: set[str],
    warnings_mod_names: set[str],
    imported_mod_consts: dict[str, dict[str, str]],
    imported_pkg_mods: set[str],
) -> None:
    """Tracks string constant assignments and local/module aliases for diagnostic APIs."""
    if isinstance(value_node, ast.Constant) and isinstance(value_node.value, str):
        consts[target_name] = value_node.value
        return
    if isinstance(value_node, ast.Name):
        rhs = value_node.id
        if rhs in consts:
            consts[target_name] = consts[rhs]
        if rhs in emit_warning_names:
            emit_warning_names.add(target_name)
        if rhs in error_ctor_names:
            error_ctor_names.add(target_name)
            error_ctor_aliases[target_name] = error_ctor_aliases.get(rhs, rhs)
        if rhs in warning_classes:
            warning_classes.add(target_name)
        if rhs in warn_names:
            warn_names.add(target_name)
        if rhs in warnings_mod_names:
            warnings_mod_names.add(target_name)
        return
    if isinstance(value_node, ast.Attribute) and isinstance(value_node.value, ast.Name):
        mod_alias = value_node.value.id
        attr = value_node.attr
        if mod_alias in warnings_mod_names and attr in {"warn", "warn_explicit"}:
            warn_names.add(target_name)
        if mod_alias in imported_mod_consts and attr in imported_mod_consts[mod_alias]:
            consts[target_name] = imported_mod_consts[mod_alias][attr]
        if mod_alias in imported_pkg_mods:
            if attr == "emit_warning":
                emit_warning_names.add(target_name)
            elif attr in _BASE_ERROR_CTORS:
                error_ctor_names.add(target_name)
                error_ctor_aliases[target_name] = attr
            elif attr in _BASE_WARNING_CLASSES:
                warning_classes.add(target_name)


def _scan_python_ast_calls(
    node: ast.AST,
    *,
    rel: str,
    is_errors_module: bool,
    is_session_module: bool,
    enclosing_fn: str | None,
    module_consts: dict[str, str],
    emit_warning_names: set[str],
    error_ctor_names: set[str],
    error_ctor_aliases: dict[str, str],
    warning_classes: set[str],
    warn_names: set[str],
    warnings_mod_names: set[str],
    imported_mod_consts: dict[str, dict[str, str]],
    imported_pkg_mods: set[str],
    emitted_warnings: list[tuple[str, int, str]],
    raised_errors: list[tuple[str, int, str]],
    scan_errors: list[str],
) -> None:
    """Recursively walks Python AST tracking enclosing function name for callsite scans."""
    next_fn = enclosing_fn
    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
        next_fn = node.name
        module_consts = dict(module_consts)
        emit_warning_names = set(emit_warning_names)
        error_ctor_names = set(error_ctor_names)
        error_ctor_aliases = dict(error_ctor_aliases)
        warning_classes = set(warning_classes)
        warn_names = set(warn_names)
        warnings_mod_names = set(warnings_mod_names)
    elif isinstance(node, ast.Assign) and len(node.targets) == 1:
        if isinstance(node.targets[0], ast.Name) and enclosing_fn is not None:
            _record_alias_or_const(
                node.targets[0].id,
                node.value,
                consts=module_consts,
                emit_warning_names=emit_warning_names,
                error_ctor_names=error_ctor_names,
                error_ctor_aliases=error_ctor_aliases,
                warning_classes=warning_classes,
                warn_names=warn_names,
                warnings_mod_names=warnings_mod_names,
                imported_mod_consts=imported_mod_consts,
                imported_pkg_mods=imported_pkg_mods,
            )
    elif (
        isinstance(node, ast.AnnAssign)
        and isinstance(node.target, ast.Name)
        and node.value is not None
        and enclosing_fn is not None
    ):
        _record_alias_or_const(
            node.target.id,
            node.value,
            consts=module_consts,
            emit_warning_names=emit_warning_names,
            error_ctor_names=error_ctor_names,
            error_ctor_aliases=error_ctor_aliases,
            warning_classes=warning_classes,
            warn_names=warn_names,
            warnings_mod_names=warnings_mod_names,
            imported_mod_consts=imported_mod_consts,
            imported_pkg_mods=imported_pkg_mods,
        )
    elif isinstance(node, ast.Call):
        callee_name: str | None = None
        is_warnings_warn = False
        if isinstance(node.func, ast.Name):
            callee_name = node.func.id
            if callee_name in warn_names:
                is_warnings_warn = True
        elif isinstance(node.func, ast.Attribute):
            callee_name = node.func.attr
            if (
                callee_name in {"warn", "warn_explicit"}
                and isinstance(node.func.value, ast.Name)
                and node.func.value.id in warnings_mod_names
            ):
                is_warnings_warn = True

        if callee_name in emit_warning_names:
            code_node: ast.AST | None = node.args[0] if node.args else None
            has_kwargs_unpack = any(kw.arg is None for kw in node.keywords)
            if code_node is None:
                for kw in node.keywords:
                    if kw.arg == "code":
                        code_node = kw.value
                        break
            if isinstance(code_node, ast.Constant) and isinstance(code_node.value, str):
                emitted_warnings.append((rel, node.lineno, code_node.value))
            elif isinstance(code_node, ast.Name):
                if code_node.id in module_consts:
                    emitted_warnings.append((rel, node.lineno, module_consts[code_node.id]))
                elif not (is_errors_module and enclosing_fn == "flush_deferred_warnings"):
                    scan_errors.append(
                        f"{rel}:{node.lineno}: emit_warning() 'code' ({code_node.id}) must be a "
                        "symbolic string literal or resolvable string constant"
                    )
            elif (
                isinstance(code_node, ast.Attribute)
                and isinstance(code_node.value, ast.Name)
                and code_node.value.id in imported_mod_consts
                and code_node.attr in imported_mod_consts[code_node.value.id]
            ):
                emitted_warnings.append(
                    (rel, node.lineno, imported_mod_consts[code_node.value.id][code_node.attr])
                )
            elif code_node is not None:
                scan_errors.append(
                    f"{rel}:{node.lineno}: emit_warning() 'code' must be a symbolic string literal"
                )
            elif has_kwargs_unpack:
                scan_errors.append(
                    f"{rel}:{node.lineno}: {callee_name}() cannot verify dynamic code argument in **kwargs"
                )
        elif callee_name in error_ctor_names:
            canonical = error_ctor_aliases.get(callee_name, callee_name)
            code_kw: ast.AST | None = None
            has_kwargs_unpack = False
            for kw in node.keywords:
                if kw.arg == "code":
                    code_kw = kw.value
                elif kw.arg is None:
                    has_kwargs_unpack = True
            is_errors_wrap = (
                is_errors_module
                and enclosing_fn == "wrap_driver_error"
                and isinstance(code_kw, ast.Name)
                and code_kw.id == "code"
            )
            is_session_wrap = (
                is_session_module
                and enclosing_fn
                in {
                    "_wrap_constructor_bridge_error",
                    "_wrap_fallback_bridge_error",
                    "_prepare_constructor_bridge_error",
                    "_prepare_fallback_bridge_error",
                }
                and isinstance(code_kw, ast.Call)
                and isinstance(code_kw.func, ast.Name)
                and code_kw.func.id == "_classify_fallback_bridge_error"
            )
            if isinstance(code_kw, ast.Constant) and isinstance(code_kw.value, str):
                raised_errors.append((rel, node.lineno, code_kw.value))
            elif isinstance(code_kw, ast.Name):
                if code_kw.id in module_consts:
                    raised_errors.append((rel, node.lineno, module_consts[code_kw.id]))
                elif not is_errors_wrap:
                    scan_errors.append(
                        f"{rel}:{node.lineno}: {callee_name}() 'code' ({code_kw.id}) must be a "
                        "symbolic string literal or resolvable string constant"
                    )
            elif (
                isinstance(code_kw, ast.Attribute)
                and isinstance(code_kw.value, ast.Name)
                and code_kw.value.id in imported_mod_consts
                and code_kw.attr in imported_mod_consts[code_kw.value.id]
            ):
                raised_errors.append(
                    (rel, node.lineno, imported_mod_consts[code_kw.value.id][code_kw.attr])
                )
            elif code_kw is not None:
                if not is_session_wrap:
                    scan_errors.append(
                        f"{rel}:{node.lineno}: {callee_name}() 'code' must be a symbolic string "
                        "literal or resolvable string constant"
                    )
            elif has_kwargs_unpack:
                scan_errors.append(
                    f"{rel}:{node.lineno}: {callee_name}() cannot verify dynamic code argument in **kwargs"
                )
            elif canonical == "SchemaValidationError":
                raised_errors.append((rel, node.lineno, "SCHEMA_VALIDATION_ERROR"))
            elif canonical == "FieldConstraintError":
                raised_errors.append((rel, node.lineno, "FIELD_CONSTRAINT_ERROR"))
            elif canonical == "VoyagerTransactionError":
                raised_errors.append((rel, node.lineno, "TRANSACTION_ERROR"))
            elif canonical == "VoyagerInputValueError":
                raised_errors.append((rel, node.lineno, "INVALID_INPUT"))
        elif is_warnings_warn:
            cat_arg: ast.AST | None = node.args[1] if len(node.args) >= 2 else None
            if cat_arg is None:
                for kw in node.keywords:
                    if kw.arg == "category":
                        cat_arg = kw.value
                        break
            if not (is_errors_module and enclosing_fn == "emit_warning"):
                is_voyager_cat = _resolve_warning_category(cat_arg, warning_classes)
                is_unknown_cat = cat_arg is not None and not _is_known_std_warning_category(cat_arg)
                if is_voyager_cat or is_unknown_cat:
                    msg_arg: ast.AST | None = node.args[0] if node.args else None
                    if msg_arg is None:
                        for kw in node.keywords:
                            if kw.arg == "message":
                                msg_arg = kw.value
                                break
                    if isinstance(msg_arg, ast.Constant) and isinstance(msg_arg.value, str):
                        m = re.match(r"^\[([A-Z][A-Z0-9_]*)\]", msg_arg.value)
                        if m is not None:
                            emitted_warnings.append((rel, node.lineno, m.group(1)))
                    if is_voyager_cat:
                        scan_errors.append(
                            f"{rel}:{node.lineno}: raw warnings.warn()/warn_explicit() with a "
                            "VoyagerWarning subclass is forbidden; use emit_warning()"
                        )
                    else:
                        scan_errors.append(
                            f"{rel}:{node.lineno}: raw warnings.warn()/warn_explicit() with an "
                            "unresolved or non-stdlib warning category is forbidden; use emit_warning()"
                        )

    for child in ast.iter_child_nodes(node):
        _scan_python_ast_calls(
            child,
            rel=rel,
            is_errors_module=is_errors_module,
            is_session_module=is_session_module,
            enclosing_fn=next_fn,
            module_consts=module_consts,
            emit_warning_names=emit_warning_names,
            error_ctor_names=error_ctor_names,
            error_ctor_aliases=error_ctor_aliases,
            warning_classes=warning_classes,
            warn_names=warn_names,
            warnings_mod_names=warnings_mod_names,
            imported_mod_consts=imported_mod_consts,
            imported_pkg_mods=imported_pkg_mods,
            emitted_warnings=emitted_warnings,
            raised_errors=raised_errors,
            scan_errors=scan_errors,
        )


def extract_python_callsite_codes(
    python_pkg_dir: Path,
) -> tuple[list[tuple[str, int, str]], list[tuple[str, int, str]], list[str]]:
    """Scans Python package AST for `emit_warning`, `VoyagerError`, `SchemaValidationError`, `VoyagerTransactionError`, `wrap_driver_error`, and raw `VoyagerWarning` emits."""
    emitted_warnings: list[tuple[str, int, str]] = []
    raised_errors: list[tuple[str, int, str]] = []
    scan_errors: list[str] = []

    py_files = (
        [python_pkg_dir] if python_pkg_dir.is_file() else sorted(python_pkg_dir.rglob("*.py"))
    )
    parsed_files: list[tuple[Path, str, ast.Module, str, bool]] = []
    module_exports: dict[str, dict[str, str]] = {}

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
        mod_name, is_pkg_init = _module_name_for_file(py_file, python_pkg_dir)
        parsed_files.append((py_file, rel, tree, mod_name, is_pkg_init))

        exported_consts: dict[str, str] = {}
        for stmt in tree.body:
            if isinstance(stmt, ast.Assign) and len(stmt.targets) == 1:
                if isinstance(stmt.targets[0], ast.Name):
                    if isinstance(stmt.value, ast.Constant) and isinstance(stmt.value.value, str):
                        exported_consts[stmt.targets[0].id] = stmt.value.value
                    elif isinstance(stmt.value, ast.Name) and stmt.value.id in exported_consts:
                        exported_consts[stmt.targets[0].id] = exported_consts[stmt.value.id]
            elif (
                isinstance(stmt, ast.AnnAssign)
                and isinstance(stmt.target, ast.Name)
                and stmt.value is not None
            ):
                if isinstance(stmt.value, ast.Constant) and isinstance(stmt.value.value, str):
                    exported_consts[stmt.target.id] = stmt.value.value
                elif isinstance(stmt.value, ast.Name) and stmt.value.id in exported_consts:
                    exported_consts[stmt.target.id] = exported_consts[stmt.value.id]
        if mod_name:
            module_exports[mod_name] = exported_consts
            if not python_pkg_dir.is_file():
                module_exports[f"{python_pkg_dir.name}.{mod_name}"] = exported_consts
        elif not python_pkg_dir.is_file():
            module_exports[python_pkg_dir.name] = exported_consts

    for py_file, rel, tree, mod_name, is_pkg_init in parsed_files:
        module_consts: dict[str, str] = {}
        emit_warning_names = {"emit_warning"}
        error_ctor_names = set(_BASE_ERROR_CTORS)
        error_ctor_aliases: dict[str, str] = {}
        warning_classes = set(_BASE_WARNING_CLASSES)
        warn_names: set[str] = set()
        warnings_mod_names = {"warnings"}
        imported_mod_consts: dict[str, dict[str, str]] = {}
        imported_pkg_mods: set[str] = set()

        for stmt in tree.body:
            if isinstance(stmt, ast.ClassDef):
                for base in stmt.bases:
                    base_name = (
                        base.id
                        if isinstance(base, ast.Name)
                        else (base.attr if isinstance(base, ast.Attribute) else None)
                    )
                    if base_name in warning_classes:
                        warning_classes.add(stmt.name)
            elif isinstance(stmt, ast.Import):
                for alias in stmt.names:
                    local_alias = alias.asname or alias.name.split(".", 1)[0]
                    if alias.name == "warnings":
                        warnings_mod_names.add(alias.asname or alias.name)
                    if alias.name in module_exports:
                        imported_mod_consts[local_alias] = module_exports[alias.name]
                        imported_pkg_mods.add(local_alias)
            elif isinstance(stmt, ast.ImportFrom):
                mod = _resolve_import_from_module(mod_name, is_pkg_init, stmt.module, stmt.level)
                target_consts = module_exports.get(mod)
                if target_consts is None and stmt.module:
                    target_consts = module_exports.get(stmt.module)
                for alias in stmt.names:
                    local_name = alias.asname or alias.name
                    if alias.name == "emit_warning":
                        emit_warning_names.add(local_name)
                    elif alias.name in _BASE_ERROR_CTORS:
                        error_ctor_names.add(local_name)
                        error_ctor_aliases[local_name] = alias.name
                    elif alias.name in _BASE_WARNING_CLASSES:
                        warning_classes.add(local_name)
                    elif mod == "warnings" and alias.name in {"warn", "warn_explicit"}:
                        warn_names.add(local_name)
                    elif target_consts is not None and alias.name in target_consts:
                        module_consts[local_name] = target_consts[alias.name]
                    elif mod in module_exports and alias.name in module_exports[mod]:
                        module_consts[local_name] = module_exports[mod][alias.name]
            elif isinstance(stmt, ast.Assign) and len(stmt.targets) == 1:
                if isinstance(stmt.targets[0], ast.Name):
                    _record_alias_or_const(
                        stmt.targets[0].id,
                        stmt.value,
                        consts=module_consts,
                        emit_warning_names=emit_warning_names,
                        error_ctor_names=error_ctor_names,
                        error_ctor_aliases=error_ctor_aliases,
                        warning_classes=warning_classes,
                        warn_names=warn_names,
                        warnings_mod_names=warnings_mod_names,
                        imported_mod_consts=imported_mod_consts,
                        imported_pkg_mods=imported_pkg_mods,
                    )
            elif (
                isinstance(stmt, ast.AnnAssign)
                and isinstance(stmt.target, ast.Name)
                and stmt.value is not None
            ):
                _record_alias_or_const(
                    stmt.target.id,
                    stmt.value,
                    consts=module_consts,
                    emit_warning_names=emit_warning_names,
                    error_ctor_names=error_ctor_names,
                    error_ctor_aliases=error_ctor_aliases,
                    warning_classes=warning_classes,
                    warn_names=warn_names,
                    warnings_mod_names=warnings_mod_names,
                    imported_mod_consts=imported_mod_consts,
                    imported_pkg_mods=imported_pkg_mods,
                )

        _scan_python_ast_calls(
            tree,
            rel=rel,
            is_errors_module=(py_file.name == "errors.py"),
            is_session_module=(py_file.name == "session.py"),
            enclosing_fn=None,
            module_consts=module_consts,
            emit_warning_names=emit_warning_names,
            error_ctor_names=error_ctor_names,
            error_ctor_aliases=error_ctor_aliases,
            warning_classes=warning_classes,
            warn_names=warn_names,
            warnings_mod_names=warnings_mod_names,
            imported_mod_consts=imported_mod_consts,
            imported_pkg_mods=imported_pkg_mods,
            emitted_warnings=emitted_warnings,
            raised_errors=raised_errors,
            scan_errors=scan_errors,
        )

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
    crates_dir: Path | None = _UNSET,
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

    rust_codes: set[str] | None = None
    rust_raised_codes: set[str] | None = None
    schema_codes: set[str] | None = None
    py_raised_codes: set[str] | None = None
    py_emitted_warning_codes: set[str] | None = None

    effective_crates_dir = (
        (DEFAULT_CRATES_DIR if rust_path == DEFAULT_RUST_ERRORS else None)
        if crates_dir is _UNSET
        else crates_dir
    )

    if rust_path is not None:
        try:
            variant_to_code, rust_cause_kinds, all_variants = extract_rust_error_info(rust_path)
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
            if all_variants is None:
                if rust_path == DEFAULT_RUST_ERRORS:
                    errors.append(f"Could not locate `ErrorCode::ALL` in {rust_path.name}")
            else:
                if len(all_variants) != len(set(all_variants)):
                    errors.append(f"ErrorCode::ALL in {rust_path.name} contains duplicate variants")
                all_set = set(all_variants)
                as_str_set = set(variant_to_code)
                missing_from_all = sorted(as_str_set - all_set)
                extra_in_all = sorted(all_set - as_str_set)
                if missing_from_all:
                    errors.append(
                        f"ErrorCode variants in as_str() missing from ErrorCode::ALL in {rust_path.name}: "
                        + ", ".join(missing_from_all)
                    )
                if extra_in_all:
                    errors.append(
                        f"ErrorCode::ALL variants missing from as_str() in {rust_path.name}: "
                        + ", ".join(extra_in_all)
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
            if effective_crates_dir is not None and effective_crates_dir.is_dir():
                rust_raised_codes = extract_rust_raised_codes(effective_crates_dir, variant_to_code)
                for code in sorted(rust_raised_codes):
                    if code not in seen_codes:
                        continue
                    if registry_raised_as.get(code) != "exception":
                        errors.append(
                            f"{code}: raised as a Rust error/exception, so registry.toml must declare "
                            f"raised_as='exception' (got {registry_raised_as.get(code)!r})"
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
                if registry_raised_as[code] not in {"report", "exception"}:
                    errors.append(
                        f"{code}: emitted via ConformanceDiagnostic in schema.rs, "
                        f"so registry.toml must declare raised_as='report' or 'exception' "
                        f"(got {registry_raised_as[code]!r})"
                    )
                elif (
                    rust_raised_codes is not None
                    and code not in rust_raised_codes
                    and registry_raised_as[code] != "report"
                ):
                    errors.append(
                        f"{code}: emitted only via ConformanceDiagnostic in schema.rs, "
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
        py_emitted_warning_codes = {code for _, _, code in emitted_warnings}
        py_raised_codes = {code for _, _, code in raised_errors}
        for rel, line_no, code in emitted_warnings:
            if code not in all_registry_warnings:
                errors.append(
                    f"{rel}:{line_no}: emit_warning({code!r}) is not registered as a Python warning "
                    "(severity='warning', raised_as='warning') in registry.toml"
                )
        for missing_warn in sorted(all_registry_warnings - py_emitted_warning_codes):
            errors.append(
                f"{missing_warn}: registered with raised_as='warning' in registry.toml, "
                f"but no emit_warning({missing_warn!r}, ...) call site was found in {python_pkg_dir.name}"
            )
        for rel, line_no, code in raised_errors:
            if code not in all_registry_errors:
                errors.append(
                    f"{rel}:{line_no}: raised error code {code!r} is not registered as an error "
                    "in registry.toml"
                )
            elif registry_raised_as.get(code) != "exception":
                errors.append(
                    f"{rel}:{line_no}: raised error code {code!r} must have raised_as='exception' "
                    f"in registry.toml (got {registry_raised_as.get(code)!r})"
                )

    all_raised: set[str] | None = None
    if rust_raised_codes is not None or py_raised_codes is not None:
        all_raised = (rust_raised_codes or set()) | (py_raised_codes or set())
    for code in sorted(seen_codes):
        ra = registry_raised_as.get(code)
        if (
            ra == "exception"
            and rust_raised_codes is not None
            and py_raised_codes is not None
            and all_raised is not None
            and code not in all_raised
        ):
            errors.append(
                f"{code}: registered with raised_as='exception', but no Rust or Python raise site was found"
            )
        elif ra == "reserved" and (
            (all_raised is not None and code in all_raised)
            or (schema_codes is not None and code in schema_codes)
            or (py_emitted_warning_codes is not None and code in py_emitted_warning_codes)
        ):
            errors.append(
                f"{code}: registered with raised_as='reserved', but a raise/emit site was found"
            )
        elif ra == "report":
            if schema_codes is not None and code not in schema_codes:
                errors.append(
                    f"{code}: registered with raised_as='report', but not emitted in schema.rs"
                )
            if all_raised is not None and code in all_raised:
                errors.append(
                    f"{code}: registered with raised_as='report', but also raised as an exception"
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
            elif rust_codes is not None and code in rust_codes:
                errors.append(
                    f"{code}: defined in Rust ErrorCode and should not be duplicated in PYTHON_ONLY_CAUSE_KINDS"
                )
        if rust_codes is not None:
            missing_non_rust_causes = sorted((seen_codes - rust_codes) - set(pyo3_causes))
            if missing_non_rust_causes:
                errors.append(
                    "Non-ErrorCode diagnostics missing from PYTHON_ONLY_CAUSE_KINDS in "
                    f"{pyo3_path.name}: " + ", ".join(missing_non_rust_causes)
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
