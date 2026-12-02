"""Unit tests for the diagnostics registry, checker script, and structured error/warning types."""

from __future__ import annotations

import importlib.util
import sys
import warnings
from collections.abc import Callable
from pathlib import Path

import pytest
import voyager_ogm
from voyager_ogm import (
    CONFORMANCE_CODES,
    DIAGNOSTIC_CODES,
    ERROR_CODES,
    WARNING_CODES,
    FieldConstraintError,
    SchemaValidationError,
    VoyagerDriverWarning,
    VoyagerError,
    VoyagerQueryWarning,
    VoyagerSchemaWarning,
    VoyagerTxWarning,
    VoyagerValueWarning,
    VoyagerWarning,
    compile_query_from_spec,
    silence_warning,
)
from voyager_ogm.errors import emit_warning, format_diagnostic

REPO_ROOT = Path(__file__).resolve().parents[3]
CHECKER_PATH = REPO_ROOT / "scripts" / "check_diagnostics.py"


def _load_checker():
    spec = importlib.util.spec_from_file_location("check_diagnostics", CHECKER_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["check_diagnostics"] = module
    spec.loader.exec_module(module)
    return module


class TestDiagnosticsRegistryChecker:
    """Verifies `scripts/check_diagnostics.py` validates the real registry and catches drift."""

    def test_repo_registry_passes_validation(self) -> None:
        checker = _load_checker()
        assert checker.validate_registry() == []
        assert checker.main([]) == 0

    def test_fails_when_required_doc_field_missing(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "SAMPLE_ERROR"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary present."
why = "Why present."
fix = ""
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("fix" in err for err in errors)

    def test_fails_when_code_missing_from_registry(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "ONLY_ONE_CODE"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        rust_rs = tmp_path / "error.rs"
        rust_rs.write_text(
            """
impl ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OnlyOneCode => "ONLY_ONE_CODE",
            Self::MissingFromRegistry => "MISSING_FROM_REGISTRY",
        }
    }
}
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=rust_rs,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("MISSING_FROM_REGISTRY" in err for err in errors)

    def test_fails_when_python_code_missing_or_extra(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "SAMPLE_ERROR"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        py_err = tmp_path / "errors.py"
        py_err.write_text(
            'ERROR_CODES = frozenset({"UNREGISTERED_CODE"})\nWARNING_CODES = frozenset()\n',
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=py_err,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("SAMPLE_ERROR" in err for err in errors)
        assert any("UNREGISTERED_CODE" in err for err in errors)

    def test_fails_on_numeric_id_prefix_and_retired_reuse(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = ["OLD_CODE"]

[[diagnostic]]
code = "VOY0001_BAD"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"

[[diagnostic]]
code = "OLD_CODE"
severity = "warning"
area = "value"
cause_kind = "engine"
raised_as = "warning"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["duckdb"]
example = "pass"
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("numeric ID" in err for err in errors)
        assert any("retired code name" in err for err in errors)

    def test_fails_when_schema_code_missing_or_severity_drifts(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "DRIFTED_CODE"
severity = "error"
area = "schema"
cause_kind = "user"
raised_as = "report"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        schema_rs = tmp_path / "schema.rs"
        schema_rs.write_text(
            """
report.add(ConformanceDiagnostic {
    severity: DiagnosticSeverity::Warning,
    code: "DRIFTED_CODE".to_string(),
    message: "msg".to_string(),
    entity_id: None,
    suggestion: None,
});
report.add(ConformanceDiagnostic {
    severity: DiagnosticSeverity::Warning,
    code: "UNREGISTERED_SCHEMA_CODE".to_string(),
    message: "msg".to_string(),
    entity_id: None,
    suggestion: None,
});
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=schema_rs,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("UNREGISTERED_SCHEMA_CODE" in err for err in errors)
        assert any("DRIFTED_CODE" in err and "severity" in err for err in errors)

    def test_fails_when_schema_fields_reordered_or_dynamic_code(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "REORDERED_CODE"
severity = "error"
area = "schema"
cause_kind = "user"
raised_as = "report"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        schema_rs = tmp_path / "schema.rs"
        schema_rs.write_text(
            """
report.add(ConformanceDiagnostic {
    code: "REORDERED_CODE".to_string(),
    message: "msg".to_string(),
    severity: DiagnosticSeverity::Warning,
    entity_id: None,
    suggestion: None,
});
report.add(ConformanceDiagnostic {
    code: format!("HELPER_{}", 1),
    severity: DiagnosticSeverity::Error,
    message: "msg".to_string(),
    entity_id: None,
    suggestion: None,
});
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=schema_rs,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("REORDERED_CODE" in err and "severity" in err for err in errors)
        assert any("static string literal" in err for err in errors)

    def test_fails_on_unregistered_python_ast_callsite_codes(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "KNOWN_ERR"
severity = "error"
area = "driver"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        pkg_dir = tmp_path / "pkg"
        pkg_dir.mkdir()
        (pkg_dir / "mod.py").write_text(
            """
def f():
    emit_warning("UNREGISTERED_WARNING", "msg")
    raise VoyagerError("boom", code="UNREGISTERED_RAISED_ERR")
def g(exc):
    return wrap_driver_error(exc, code="UNREGISTERED_WRAP_ERR")
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=pkg_dir,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("UNREGISTERED_WARNING" in err for err in errors)
        assert any("UNREGISTERED_RAISED_ERR" in err for err in errors)
        assert any("UNREGISTERED_WRAP_ERR" in err for err in errors)

    def test_fails_on_invalid_engines_and_cause_kind_and_dialect_drift(
        self, tmp_path: Path
    ) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "UNSUPPORTED_DIALECT"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Use cypher or sql_pgq."
engines = ["not_an_engine"]
example = "pass"
""",
            encoding="utf-8",
        )
        rust_rs = tmp_path / "error.rs"
        rust_rs.write_text(
            """
impl ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnsupportedDialect => "UNSUPPORTED_DIALECT",
        }
    }
    pub fn cause_kind(&self) -> &'static str {
        match self {
            Self::UnsupportedDialect => "engine",
        }
    }
}
""",
            encoding="utf-8",
        )
        emitters_rs = tmp_path / "mod.rs"
        emitters_rs.write_text(
            'pub const SUPPORTED_QUERY_DIALECTS: &[&str] = &["cypher", "falkordb", "duck_pgq"];\n',
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=rust_rs,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=emitters_rs,
            pyo3_path=None,
        )
        assert any("invalid engines" in err for err in errors)
        assert any("ErrorCode::cause_kind()" in err for err in errors)
        assert any("SUPPORTED_QUERY_DIALECTS" in err for err in errors)

    def test_fails_when_raised_as_drifts_against_rust_raise_sites(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg_text = (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")
        mut_reg = reg_text.replace(
            'code = "CONNECTION_FAILED"\nseverity = "error"\narea = "driver"\ncause_kind = "transient"\nraised_as = "exception"',
            'code = "CONNECTION_FAILED"\nseverity = "error"\narea = "driver"\ncause_kind = "transient"\nraised_as = "reserved"',
            1,
        )
        assert mut_reg != reg_text
        reg = tmp_path / "registry.toml"
        reg.write_text(mut_reg, encoding="utf-8")
        errors = checker.validate_registry(reg)
        assert any("CONNECTION_FAILED" in err and "raised_as='exception'" in err for err in errors)

    def test_fails_on_emit_warning_constant_alias_and_raw_voyager_warning(
        self, tmp_path: Path
    ) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "KNOWN_WARN"
severity = "warning"
area = "value"
cause_kind = "engine"
raised_as = "warning"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        pkg_dir = tmp_path / "pkg"
        pkg_dir.mkdir()
        (pkg_dir / "mod.py").write_text(
            """
import warnings
from voyager_ogm.errors import VoyagerWarning
from voyager_ogm.errors import emit_warning as ew

BAD_CONST = "UNREGISTERED_CONST_WARN"

def f(dynamic_name: str) -> None:
    emit_warning(BAD_CONST, "msg")
    emit_warning(dynamic_name, "msg")
    ew("UNREGISTERED_ALIAS_WARN", "msg")
    warnings.warn("[UNREGISTERED_RAW_WARN] boom.", VoyagerWarning)
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=pkg_dir,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("UNREGISTERED_CONST_WARN" in err for err in errors)
        assert any("dynamic_name" in err for err in errors)
        assert any("UNREGISTERED_ALIAS_WARN" in err for err in errors)
        assert any("UNREGISTERED_RAW_WARN" in err for err in errors)
        assert any("raw warnings.warn()" in err for err in errors)

    def test_fails_on_alias_imported_constant_reserved_and_variable_category_bypasses(
        self, tmp_path: Path
    ) -> None:
        checker = _load_checker()
        base_reg = (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")

        def _validate(pkg: dict[str, str], reg_text: str = base_reg) -> list[str]:
            reg = tmp_path / "registry.toml"
            reg.write_text(reg_text, encoding="utf-8")
            pkg_dir = tmp_path / "pkg"
            if pkg_dir.exists():
                import shutil

                shutil.rmtree(pkg_dir)
            pkg_dir.mkdir()
            for fname, src in pkg.items():
                (pkg_dir / fname).write_text(src, encoding="utf-8")
            return checker.validate_registry(
                reg,
                rust_path=REPO_ROOT / "crates" / "voyager-ogm" / "src" / "error.rs",
                python_path=None,
                schema_path=None,
                python_pkg_dir=pkg_dir,
                emitters_path=REPO_ROOT / "crates" / "voyager-ogm" / "src" / "emitters" / "mod.rs",
                pyo3_path=REPO_ROOT / "crates" / "voyager-pyo3" / "src" / "lib.rs",
            )

        # (a) Local alias of emit_warning
        errs_a = _validate(
            {
                "m.py": (
                    "from voyager_ogm.errors import emit_warning\n"
                    "ew = emit_warning\n"
                    "def f() -> None:\n    ew('BRAND_NEW_WARN', 'x')\n"
                )
            }
        )
        assert any("BRAND_NEW_WARN" in e for e in errs_a)

        # (b) Local alias of VoyagerError
        errs_b = _validate(
            {
                "m.py": (
                    "from voyager_ogm import VoyagerError\n"
                    "VE = VoyagerError\n"
                    "def f() -> None:\n    raise VE('x', code='BRAND_NEW_ERR')\n"
                )
            }
        )
        assert any("BRAND_NEW_ERR" in e for e in errs_b)

        # (c) Error code imported from a sibling module + unresolvable dynamic name
        errs_c = _validate(
            {
                "m.py": (
                    "from voyager_ogm import VoyagerError\n"
                    "from other import CODE\n"
                    "def f(dyn: str) -> None:\n"
                    "    if dyn:\n        raise VoyagerError('x', code=CODE)\n"
                    "    raise VoyagerError('y', code=dyn)\n"
                ),
                "other.py": "CODE = 'BRAND_NEW_ERR2'\n",
            }
        )
        assert any("BRAND_NEW_ERR2" in e for e in errs_c)
        assert any("dyn" in e and "VoyagerError()" in e for e in errs_c)

        # (d) Local alias of warnings.warn
        errs_d = _validate(
            {
                "m.py": (
                    "import warnings\n"
                    "from voyager_ogm.errors import VoyagerWarning\n"
                    "w = warnings.warn\n"
                    "def f() -> None:\n    w('[BRAND_NEW_WARN_W] x', VoyagerWarning)\n"
                )
            }
        )
        assert any("raw warnings.warn()" in e for e in errs_d)
        assert any("BRAND_NEW_WARN_W" in e for e in errs_d)

        # (e) Raw warnings.warn with a variable / unresolved category
        errs_e = _validate(
            {
                "m.py": (
                    "import warnings\n"
                    "from voyager_ogm.errors import VoyagerWarning\n"
                    "def f(unknown_cat: type[Warning]) -> None:\n"
                    "    cat = VoyagerWarning\n"
                    "    warnings.warn('[BRAND_NEW_WARN2] x', cat)\n"
                    "    warnings.warn('plain', unknown_cat)\n"
                )
            }
        )
        assert any("VoyagerWarning subclass" in e for e in errs_e)
        assert any("unresolved or non-stdlib warning category" in e for e in errs_e)

        # (f) Reserved code raised via imported constant
        mut_reg = base_reg.replace(
            'code = "MISSING_COORDINATES"\nseverity = "error"\narea = "value"\ncause_kind = "user"\nraised_as = "exception"',
            'code = "MISSING_COORDINATES"\nseverity = "error"\narea = "value"\ncause_kind = "user"\nraised_as = "reserved"',
            1,
        )
        assert mut_reg != base_reg
        errs_f = _validate(
            {
                "m.py": (
                    "from voyager_ogm import VoyagerError\n"
                    "from other import CODE\n"
                    "def f() -> None:\n    raise VoyagerError('x', code=CODE)\n"
                ),
                "other.py": "CODE = 'MISSING_COORDINATES'\n",
            },
            reg_text=mut_reg,
        )
        assert any("MISSING_COORDINATES" in e and "reserved" in e for e in errs_f)

    def test_kwargs_unpack_requires_literal_code(self, tmp_path: Path) -> None:
        checker = _load_checker()
        base_reg = (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")

        def _validate(src: str) -> list[str]:
            reg = tmp_path / "registry.toml"
            reg.write_text(base_reg, encoding="utf-8")
            pkg_dir = tmp_path / "pkg"
            if pkg_dir.exists():
                import shutil

                shutil.rmtree(pkg_dir)
            pkg_dir.mkdir()
            (pkg_dir / "m.py").write_text(src, encoding="utf-8")
            return checker.validate_registry(
                reg,
                rust_path=REPO_ROOT / "crates" / "voyager-ogm" / "src" / "error.rs",
                python_path=None,
                schema_path=None,
                python_pkg_dir=pkg_dir,
                emitters_path=REPO_ROOT / "crates" / "voyager-ogm" / "src" / "emitters" / "mod.rs",
                pyo3_path=REPO_ROOT / "crates" / "voyager-pyo3" / "src" / "lib.rs",
            )

        bad_cases = [
            (
                "from voyager_ogm import VoyagerError\n"
                "def f() -> None:\n    raise VoyagerError('x', **{'code': 'BRAND_NEW'})\n"
            ),
            (
                "from voyager_ogm import VoyagerError\n"
                "KW = {'code': 'BRAND_NEW'}\n"
                "def f() -> None:\n    raise VoyagerError('x', **KW)\n"
            ),
            (
                "from voyager_ogm.errors import wrap_driver_error\n"
                "KW = {'code': 'BRAND_NEW'}\n"
                "def f(exc: Exception) -> Exception:\n    return wrap_driver_error(exc, **KW)\n"
            ),
            (
                "from voyager_ogm.errors import emit_warning\n"
                "KW = {'code': 'BRAND_NEW', 'message': 'x'}\n"
                "def f() -> None:\n    emit_warning(**KW)\n"
            ),
            (
                "from voyager_ogm.errors import SchemaValidationError\n"
                "KW = {'code': 'BRAND_NEW'}\n"
                "def f() -> None:\n    raise SchemaValidationError('x', **KW)\n"
            ),
        ]
        for bad_src in bad_cases:
            errs = _validate(bad_src)
            assert any("cannot verify dynamic code argument" in e for e in errs), errs

        good_src = (
            "from voyager_ogm import VoyagerError\n"
            "from voyager_ogm.errors import SchemaValidationError, emit_warning, wrap_driver_error\n"
            "def f(exc: Exception, extra: dict) -> None:\n"
            "    if extra:\n"
            "        raise VoyagerError('x', code='CONNECTION_FAILED', **extra)\n"
            "    if not exc:\n"
            "        raise SchemaValidationError('x', code='SCHEMA_VALIDATION_ERROR', **extra)\n"
            "    emit_warning('DUCKDB_UNION_POLARS_FALLBACK', 'msg', **extra)\n"
            "    emit_warning(code='DUCKDB_UNION_POLARS_FALLBACK', message='msg', **extra)\n"
            "    raise wrap_driver_error(exc, code='CONNECTION_FAILED', **extra)\n"
        )
        good_errs = _validate(good_src)
        assert not any("cannot verify dynamic code argument" in e for e in good_errs), good_errs
        assert not any("m.py" in e for e in good_errs), good_errs

    def test_fails_when_warning_cause_kind_drifts_or_missing_in_pyo3(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg_text = (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")
        mut_reg = reg_text.replace(
            'code = "DUCKDB_UNION_POLARS_FALLBACK"\nseverity = "warning"\narea = "value"\ncause_kind = "engine"',
            'code = "DUCKDB_UNION_POLARS_FALLBACK"\nseverity = "warning"\narea = "value"\ncause_kind = "user"',
            1,
        )
        assert mut_reg != reg_text
        reg = tmp_path / "registry.toml"
        reg.write_text(mut_reg, encoding="utf-8")
        errors = checker.validate_registry(reg)
        assert any(
            "DUCKDB_UNION_POLARS_FALLBACK" in err and "PYTHON_ONLY_CAUSE_KINDS" in err
            for err in errors
        )

        # Also catch a new non-ErrorCode diagnostic missing from PYTHON_ONLY_CAUSE_KINDS.
        extra_reg = (
            reg_text
            + """
[[diagnostic]]
code = "NEW_PY_CODE"
severity = "error"
area = "bridge"
cause_kind = "user"
raised_as = "exception"
rust = false
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
"""
        )
        reg2 = tmp_path / "registry2.toml"
        reg2.write_text(extra_reg, encoding="utf-8")
        errors2 = checker.validate_registry(
            reg2,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
        )
        assert any("NEW_PY_CODE" in err and "PYTHON_ONLY_CAUSE_KINDS" in err for err in errors2)

    def test_fails_when_registered_warning_has_no_callsite(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "NEVER_EMITTED_WARNING"
severity = "warning"
area = "value"
cause_kind = "engine"
raised_as = "warning"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        pkg_dir = tmp_path / "pkg"
        pkg_dir.mkdir()
        (pkg_dir / "mod.py").write_text("x = 1\n", encoding="utf-8")
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=pkg_dir,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("NEVER_EMITTED_WARNING" in err and "no emit_warning" in err for err in errors)

    def test_fails_when_error_code_all_mismatches_as_str(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "ONE_CODE"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"

[[diagnostic]]
code = "TWO_CODE"
severity = "error"
area = "query"
cause_kind = "user"
raised_as = "exception"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        rust_rs = tmp_path / "error.rs"
        rust_rs.write_text(
            """
impl ErrorCode {
    pub const ALL: &'static [ErrorCode] = &[
        Self::OneCode,
    ];
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OneCode => "ONE_CODE",
            Self::TwoCode => "TWO_CODE",
        }
    }
}
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=rust_rs,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("TwoCode" in err and "ErrorCode::ALL" in err for err in errors)

    def test_ignores_return_type_signature_and_rejects_helper_constructor(
        self, tmp_path: Path
    ) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "REPORT_CODE"
severity = "error"
area = "schema"
cause_kind = "user"
raised_as = "report"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        schema_rs = tmp_path / "schema.rs"
        schema_rs.write_text(
            """
fn ok_builder() -> ConformanceDiagnostic {
    ConformanceDiagnostic {
        code: "REPORT_CODE".to_string(),
        severity: DiagnosticSeverity::Error,
        message: "ok".to_string(),
        entity_id: None,
        suggestion: None,
    }
}
""",
            encoding="utf-8",
        )
        errors_ok = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=schema_rs,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert errors_ok == []

        schema_helper = tmp_path / "schema_helper.rs"
        schema_helper.write_text(
            """
fn bad_builder() -> ConformanceDiagnostic {
    ConformanceDiagnostic::new("REPORT_CODE", DiagnosticSeverity::Error)
}
""",
            encoding="utf-8",
        )
        errors_helper = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=schema_helper,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert any("helper call is forbidden" in err for err in errors_helper)

    def test_brace_matching_and_field_split_skip_char_literals_and_raw_strings(
        self, tmp_path: Path
    ) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "RAW_LITERAL_CODE"
severity = "error"
area = "schema"
cause_kind = "user"
raised_as = "report"
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        schema_rs = tmp_path / "schema.rs"
        schema_rs.write_text(
            """
fn with_literals<'a>(_: &'a str) -> ConformanceDiagnostic {
    let _ch = '{';
    let _esc = '\\'';
    let _raw = r#"{"}"#;
    ConformanceDiagnostic {
        code: "RAW_LITERAL_CODE".to_string(),
        severity: DiagnosticSeverity::Error,
        message: r#"has } and '{'"#.to_string(),
        entity_id: None,
        suggestion: None,
    }
}
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=schema_rs,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
        )
        assert errors == []

    def test_registry_examples_parse_and_avoid_known_wrong_apis(self) -> None:
        import ast
        import builtins
        import tomllib
        from typing import Any

        from voyager_ogm import (
            Field,
            Node,
            Point,
            Query,
            Relationship,
            SchemaManager,
            SchemaRegistry,
            Session,
            extract_topology_from_query,
            validate_graph_name,
            validate_query,
        )
        from voyager_ogm.query import CompiledQuery, ConformanceReport
        from voyager_ogm.session import ExecutionResult
        from voyager_ogm.stream import ResultStream
        from voyager_ogm.transaction import Transaction
        from voyager_ogm.unit_of_work import UnitOfWork

        # Examples that require a live database or provisioned graph schema to execute;
        # every other example runs offline in an isolated sandbox namespace.
        live_db_examples: dict[str, str] = {
            "INVALID_URI": "Constructs Session('postgresql://...') which eagerly dials a live PostgreSQL server",
            "MISSING_FIELD": "Executes a graph Query against a provisioned live database",
            "POOL_EXHAUSTED": "Streams a graph Query against a provisioned live database",
            "CLOSED": "Executes a graph Query inside Session(uri) against a provisioned live database",
            "ARROW_ERROR": "Executes a graph Query to Arrow against a provisioned live database",
            "TRANSACTION_ERROR": "Executes a graph Query inside session.transaction() against a provisioned live database",
            "RUNTIME_PARAM_KEY_COLLISION": "Executes a graph Query with parameters against a provisioned live database",
        }
        expected_error_examples: dict[str, str] = {
            "INVALID_SPEC": "INVALID_SPEC",
        }

        data = tomllib.loads(
            (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")
        )
        entries = data["diagnostic"]
        all_codes = {entry["code"] for entry in entries}
        assert set(live_db_examples) <= all_codes
        assert set(expected_error_examples) <= all_codes

        forbidden = (
            "registry.register(",
            "SchemaManager(session)",
            "sync_models",
            "raise_for_errors",
            "auth=(",
            "params=",
        )

        exported_symbols: dict[str, Any] = {
            name: getattr(voyager_ogm, name)
            for name in getattr(voyager_ogm, "__all__", [])
            if hasattr(voyager_ogm, name)
        }
        exported_symbols["voyager_ogm"] = voyager_ogm
        builtin_names = set(dir(builtins))
        query_builder_methods = {"match", "to", "node", "hops", "where", "return_"}
        call_return_types: dict[Any, Any] = {
            Session: Session,
            Query: Query,
            validate_query: ConformanceReport,
            SchemaRegistry.global_registry: SchemaRegistry,
            Session.execute: ExecutionResult,
            Session.stream: ResultStream,
            Session.transaction: Transaction,
            Session.unit_of_work: UnitOfWork,
            Query.compile: CompiledQuery,
        }

        def resolve_expr(
            expr: ast.AST,
            env_types: dict[str, Any],
            local_names: set[str],
            code: str,
        ) -> Any:
            if isinstance(expr, ast.Name):
                if expr.id in env_types:
                    return env_types[expr.id]
                if expr.id in builtin_names or expr.id in local_names:
                    return None
                return None
            if isinstance(expr, ast.Attribute):
                target = resolve_expr(expr.value, env_types, local_names, code)
                if target is None:
                    return None
                assert hasattr(target, expr.attr), (
                    f"{code}: attribute {expr.attr!r} does not exist on {target!r}"
                )
                return getattr(target, expr.attr)
            if isinstance(expr, ast.Call):
                callee = resolve_expr(expr.func, env_types, local_names, code)
                if callee is None:
                    return None
                if (
                    isinstance(expr.func, ast.Attribute)
                    and expr.func.attr in query_builder_methods
                    and resolve_expr(expr.func.value, env_types, local_names, code) is Query
                ):
                    return Query
                return call_return_types.get(callee)
            return None

        def check_example_calls(tree: ast.Module, code: str) -> None:
            env_types: dict[str, Any] = dict(exported_symbols)
            env_types.update(
                {
                    "session": Session,
                    "query": Query,
                    "q": Query,
                    "registry": SchemaRegistry,
                    "Person": Node,
                    "Knows": Relationship,
                    "p": Node,
                    "f": Node,
                }
            )
            local_names: set[str] = set()
            for node in ast.walk(tree):
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                    local_names.add(node.name)
                elif isinstance(node, ast.Import):
                    for alias in node.names:
                        local_names.add(alias.asname or alias.name.split(".")[0])
                elif isinstance(node, ast.ImportFrom):
                    for alias in node.names:
                        local_names.add(alias.asname or alias.name)
                elif isinstance(node, ast.Assign):
                    val_type = resolve_expr(node.value, env_types, local_names, code)
                    for target in node.targets:
                        if isinstance(target, ast.Name):
                            local_names.add(target.id)
                            if val_type is not None:
                                env_types[target.id] = val_type
                elif isinstance(node, ast.With):
                    for item in node.items:
                        ctx_type = resolve_expr(item.context_expr, env_types, local_names, code)
                        if isinstance(item.optional_vars, ast.Name):
                            local_names.add(item.optional_vars.id)
                            if ctx_type is not None:
                                env_types[item.optional_vars.id] = ctx_type
            for node in ast.walk(tree):
                if isinstance(node, ast.Call):
                    if isinstance(node.func, ast.Name):
                        name = node.func.id
                        if name not in builtin_names and name not in local_names:
                            assert name in env_types, (
                                f"{code}: calls unknown symbol {name!r} "
                                "(not exported by voyager_ogm)"
                            )
                    else:
                        resolve_expr(node.func, env_types, local_names, code)

        for entry in entries:
            code = entry["code"]
            src = entry["example"]
            tree = ast.parse(src, filename=f"registry.toml:{code}")
            for field in ("example", "why", "fix"):
                text = entry[field]
                for bad in forbidden:
                    assert bad not in text, f"{code}.{field} contains invalid API snippet {bad!r}"
            check_example_calls(tree, code)

            if code in live_db_examples:
                assert live_db_examples[code]
                continue

            class Person(Node):
                name: str
                age: int

            class Knows(Relationship):
                since: int = 0

            p = Person.alias("p")
            f = Person.alias("f")
            query = Query.match(p).where(p.age > 0).return_(p.name)
            q = Query.match(p)
            isolated_reg = SchemaRegistry()
            Person.register_schema(isolated_reg)
            Knows.register_schema(isolated_reg)
            sess = Session("duckdb://:memory:")
            ns: dict[str, Any] = {
                "voyager_ogm": voyager_ogm,
                "Node": Node,
                "Relationship": Relationship,
                "Field": Field,
                "Query": Query,
                "SchemaManager": SchemaManager,
                "SchemaRegistry": SchemaRegistry,
                "Session": Session,
                "Point": Point,
                "validate_query": validate_query,
                "compile_query_from_spec": compile_query_from_spec,
                "extract_topology_from_query": extract_topology_from_query,
                "VoyagerError": VoyagerError,
                "Person": Person,
                "Knows": Knows,
                "p": p,
                "f": f,
                "query": query,
                "q": q,
                "session": sess,
                "uri": "duckdb://:memory:",
                "validate_graph_name": validate_graph_name,
                "registry": isolated_reg,
            }
            try:
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore")
                    compiled = compile(src, f"registry.toml:{code}", "exec")
                    if code in expected_error_examples:
                        with pytest.raises(VoyagerError) as exc_info:
                            exec(compiled, ns)
                        assert exc_info.value.code == expected_error_examples[code]
                    else:
                        exec(compiled, ns)
            finally:
                sess.close()
                new_sess = ns.get("session")
                if isinstance(new_sess, Session) and new_sess is not sess:
                    new_sess.close()


class TestStructuredErrorAttributes:
    """Verifies VoyagerError, SchemaValidationError, and FieldConstraintError attributes."""

    def test_python_voyager_error_attributes_and_isolation(self) -> None:
        err1 = VoyagerError(
            "bad input",
            code="INVALID_SPEC",
            context={"dialect": "cypher"},
            docs_url=None,
        )
        err2 = VoyagerError("other", code="INVALID_CLAUSE")

        assert isinstance(err1, ValueError)
        assert err1.code == "INVALID_SPEC"
        assert err1.severity == "error"
        assert err1.context == {"dialect": "cypher"}
        assert err1.docs_url is None
        assert err1.path is None
        assert err1.skipped == []

        err1.context["mutated"] = True
        assert err2.context == {}

    def test_rust_raised_voyager_error_has_structured_attributes(self) -> None:
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec({"spec_version": 999}, dialect="cypher")

        err = exc_info.value
        assert isinstance(err, ValueError)
        assert err.code == "INVALID_SPEC"
        assert err.severity == "error"
        assert err.docs_url is None
        assert isinstance(err.context, dict)
        assert err.path == "/spec_version"
        assert err.context.get("path") == "/spec_version"
        assert err.skipped == []

        # Mutating one Rust-raised error's context must not leak onto another.
        err.context["extra"] = "isolated"
        with pytest.raises(VoyagerError) as exc_info2:
            compile_query_from_spec({"spec_version": 999}, dialect="cypher")
        assert "extra" not in exc_info2.value.context

    def test_schema_validation_error_inherits_voyager_error(self) -> None:
        err = SchemaValidationError("bad schema")
        assert isinstance(err, SchemaValidationError)
        assert isinstance(err, VoyagerError)
        assert isinstance(err, ValueError)
        assert err.code == "SCHEMA_VALIDATION_ERROR"
        assert err.severity == "error"
        assert err.context == {}
        assert err.docs_url is None
        from voyager_ogm.query import SchemaValidationError as QuerySchemaValidationError

        assert voyager_ogm.models.SchemaValidationError is SchemaValidationError
        assert QuerySchemaValidationError is SchemaValidationError

    def test_field_constraint_error_inherits_schema_and_voyager_error(self) -> None:
        err = FieldConstraintError("Person", "age", "ge", -5)
        assert isinstance(err, FieldConstraintError)
        assert isinstance(err, SchemaValidationError)
        assert isinstance(err, VoyagerError)
        assert isinstance(err, ValueError)
        assert err.code == "FIELD_CONSTRAINT_ERROR"
        assert err.severity == "error"
        assert err.docs_url is None
        assert err.model_name == "Person"
        assert err.field == "age"
        assert err.constraint == "ge"
        assert err.value == -5
        assert err.context == {"model": "Person", "field": "age", "constraint": "ge"}


class TestVoyagerWarningsAndSilencing:
    """Verifies VoyagerWarning hierarchy, message anatomy, and targeted silence_warning."""

    def test_warning_hierarchy_and_exports(self) -> None:
        for cls in (
            VoyagerValueWarning,
            VoyagerSchemaWarning,
            VoyagerQueryWarning,
            VoyagerDriverWarning,
            VoyagerTxWarning,
        ):
            assert issubclass(cls, VoyagerWarning)
            assert issubclass(cls, UserWarning)
        assert DIAGNOSTIC_CODES == ERROR_CODES | WARNING_CODES | CONFORMANCE_CODES
        assert "DUCKDB_UNION_POLARS_FALLBACK" in WARNING_CODES
        assert "UNDECLARED_PROPERTY" in CONFORMANCE_CODES
        assert "UNDIRECTED_TRAVERSAL" in CONFORMANCE_CODES
        assert "UNDECLARED_PROPERTY" not in WARNING_CODES
        assert "UNDIRECTED_TRAVERSAL" not in WARNING_CODES
        assert "INVALID_SPEC" in ERROR_CODES
        assert "INVALID_PATH" in ERROR_CODES

    def test_format_diagnostic_anatomy(self) -> None:
        msg = format_diagnostic(
            "DUCKDB_UNION_POLARS_FALLBACK",
            "Column 'u' was converted to a struct",
            cause="Polars cannot import Arrow union types",
            fix="Use execute_to_arrow() to keep native unions",
        )
        assert msg == (
            "[DUCKDB_UNION_POLARS_FALLBACK] Column 'u' was converted to a struct. "
            "Cause: Polars cannot import Arrow union types. "
            "Fix: Use execute_to_arrow() to keep native unions."
        )

    @pytest.mark.parametrize(
        ("code", "message", "fix", "expected"),
        [
            ("X_CODE", "", None, "[X_CODE]"),
            ("X_CODE", "   ", None, "[X_CODE]"),
            ("X_CODE", "", "Retry", "[X_CODE] Fix: Retry."),
            ("X_CODE", "why did this fail?", None, "[X_CODE] why did this fail?"),
            ("X_CODE", "watch out!", None, "[X_CODE] watch out!"),
            ("X_CODE", "call `execute()`", None, "[X_CODE] call `execute()`."),
            ("X_CODE", "see 'foo'", None, "[X_CODE] see 'foo'."),
            ("X_CODE", "boom...", None, "[X_CODE] boom..."),
            ("X_CODE", "boom.", None, "[X_CODE] boom."),
            ("X_CODE", "why?.", None, "[X_CODE] why?"),
            ("X_CODE", 'he said "done."', None, '[X_CODE] he said "done."'),
            (
                "X_CODE",
                "Point requires 'y'",
                "Provide y",
                "[X_CODE] Point requires 'y'. Fix: Provide y.",
            ),
        ],
        ids=[
            "empty-message",
            "whitespace-message",
            "empty-message-with-fix",
            "question-mark-preserved",
            "exclamation-preserved",
            "backtick-period-added",
            "single-quote-period-added",
            "ellipsis-preserved",
            "trailing-period-preserved",
            "question-then-period-trimmed",
            "quoted-period-preserved",
            "message-and-fix",
        ],
    )
    def test_format_diagnostic_punctuation_and_empty_message(
        self, code: str, message: str, fix: str | None, expected: str
    ) -> None:
        assert format_diagnostic(code, message, fix=fix) == expected

    def test_format_diagnostic_multiline_body_separates_cause_and_fix(self) -> None:
        msg = format_diagnostic(
            "SCHEMA_ERROR",
            "Skipped constraints:\n  - constraint 1\n  - constraint 2",
            cause="Community Edition",
            fix="Drop constraints",
        )
        assert msg == (
            "[SCHEMA_ERROR] Skipped constraints:\n"
            "  - constraint 1\n"
            "  - constraint 2\n"
            "Cause: Community Edition. Fix: Drop constraints."
        )

    def test_silence_warning_suppresses_only_targeted_code(self) -> None:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            silence_warning("DUCKDB_UNION_POLARS_FALLBACK")

            emit_warning(
                "DUCKDB_UNION_POLARS_FALLBACK",
                "converted union column",
                area="value",
            )
            emit_warning(
                "DUCKDB_UNION_POLARS_FALLBACK_EXTRA",
                "different code with shared prefix",
                area="value",
            )
            emit_warning(
                "RUNTIME_PARAM_KEY_COLLISION",
                "parameter collision",
                area="query",
            )

        messages = [str(w.message) for w in caught]
        assert len(messages) == 2
        assert all("[DUCKDB_UNION_POLARS_FALLBACK] " not in m for m in messages)
        assert any(m.startswith("[DUCKDB_UNION_POLARS_FALLBACK_EXTRA] ") for m in messages)
        assert any(m.startswith("[RUNTIME_PARAM_KEY_COLLISION] ") for m in messages)
        assert caught[0].category is VoyagerValueWarning
        assert caught[1].category is VoyagerQueryWarning

    def test_silence_warning_rejects_empty_code(self) -> None:
        with pytest.raises(ValueError):
            silence_warning("")
        with pytest.raises(ValueError):
            silence_warning("   ")

    def test_silence_warning_rejects_unknown_code_with_suggestion(self) -> None:
        with pytest.raises(ValueError, match="Unknown warning code"):
            silence_warning("NOT_A_REAL_CODE")
        with pytest.raises(ValueError, match="DUCKDB_UNION_POLARS_FALLBACK"):
            silence_warning("DUCKDB_UNION_POLARS_FALLBAC")

    def test_silence_warning_rejects_conformance_report_codes(self) -> None:
        for report_code in ("UNDECLARED_PROPERTY", "UNDIRECTED_TRAVERSAL"):
            with pytest.raises(ValueError, match="conformance report code"):
                silence_warning(report_code)

    def test_no_raw_user_warning_calls_in_package(self) -> None:
        import ast

        pkg_dir = REPO_ROOT / "packages" / "python" / "voyager_ogm"
        offenders: list[str] = []
        for py_file in sorted(pkg_dir.rglob("*.py")):
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(py_file))
            for node in ast.walk(tree):
                if (
                    isinstance(node, ast.Call)
                    and isinstance(node.func, ast.Attribute)
                    and node.func.attr == "warn"
                ):
                    cat_arg = node.args[1] if len(node.args) >= 2 else None
                    if cat_arg is None:
                        for kw in node.keywords:
                            if kw.arg == "category":
                                cat_arg = kw.value
                                break
                    if isinstance(cat_arg, ast.Name) and cat_arg.id == "UserWarning":
                        offenders.append(f"{py_file.relative_to(REPO_ROOT)}:{node.lineno}")
        assert offenders == [], f"Found raw UserWarning calls: {offenders}"

    def test_migrated_session_warnings_emit_typed_codes_and_silence(self) -> None:
        from voyager_ogm import CompiledQuery, MockBridge, Session

        session = Session(MockBridge(), enable_identity_map=False)
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            session.unit_of_work()
        assert len(caught) == 1
        assert caught[0].category is VoyagerTxWarning
        assert str(caught[0].message).startswith("[UNIT_OF_WORK_IDENTITY_MAP_DISABLED] ")

        with warnings.catch_warnings(record=True) as caught_silenced:
            warnings.simplefilter("always")
            silence_warning("UNIT_OF_WORK_IDENTITY_MAP_DISABLED")
            session.unit_of_work()
            compiled = CompiledQuery(
                statement="MATCH (p:Person) WHERE p.name = $p0 RETURN p",
                parameters={"p0": "Ada"},
            )
            session.execute(compiled, parameters={"p0": "Grace"})

        assert len(caught_silenced) == 1
        assert caught_silenced[0].category is VoyagerQueryWarning
        assert str(caught_silenced[0].message).startswith("[RUNTIME_PARAM_KEY_COLLISION] ")


class TestDuckDbMultistatementParamsError:
    """Verifies #447: DuckDB multi-statement parameter limitation raises coded VoyagerError."""

    def test_multistatement_params_outside_last_raises_coded_error(self) -> None:
        from voyager_ogm import Session

        with Session("duckdb://:memory:") as session:
            stmt = "CREATE TABLE t447 AS SELECT $v AS x; SELECT * FROM t447"
            with pytest.raises(VoyagerError) as exc_info:
                session.execute(stmt, parameters={"v": 1})

            err = exc_info.value
            assert err.code == "DUCKDB_MULTISTATEMENT_PARAMS"
            assert err.severity == "error"
            assert err.docs_url is None
            assert err.context["engine"] == "duckdb"
            assert err.context["backend"] == "bridge"
            assert "native_code" not in err.context
            assert err.context.get("native_error_type") == "NotImplementedException"
            assert err.__cause__ is not None
            assert (
                "prepared parameters are only supported for the last statement"
                in str(err.__cause__).lower()
            )
            msg = str(err)
            assert msg.startswith("[DUCKDB_MULTISTATEMENT_PARAMS] ")
            assert "DuckDB" in msg
            assert "Split" in msg or "last statement" in msg

            with pytest.raises(VoyagerError) as arrow_exc:
                session.execute_to_arrow(stmt, parameters={"v": 1})
            assert arrow_exc.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"
            assert arrow_exc.value.__cause__ is not None

            with pytest.raises(VoyagerError) as polars_exc:
                session.execute_to_polars(stmt, parameters={"v": 1})
            assert polars_exc.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"
            assert polars_exc.value.__cause__ is not None

            with pytest.raises(VoyagerError) as stream_exc:
                with session.stream(stmt, parameters={"v": 1}):
                    pass
            assert stream_exc.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"
            assert stream_exc.value.__cause__ is not None

    def test_multistatement_params_only_in_last_statement_succeeds(self) -> None:
        from voyager_ogm import Session

        with Session("duckdb://:memory:") as session:
            rows = session.execute(
                "CREATE TABLE t447_ok (x INTEGER); "
                "INSERT INTO t447_ok VALUES (1), (2); "
                "SELECT x FROM t447_ok WHERE x = $v",
                parameters={"v": 2},
            ).all()
            assert rows == [{"x": 2}]


class TestDriverErrorContextWrapping:
    """Verifies __cause__ and .context['native_code'] preservation without leaking secrets."""

    def test_extract_native_error_code_variants(self) -> None:
        from voyager_ogm.errors import extract_native_error_code, wrap_driver_error

        class FakePgError(Exception):
            sqlstate = "42P01"

        class FakeNeoError(Exception):
            code = "Neo.ClientError.Statement.SyntaxError"

        pg_exc = FakePgError("relation does not exist")
        wrapped_pg = wrap_driver_error(pg_exc, engine="postgres", backend="bridge")
        assert wrapped_pg.code == "EXECUTION_ERROR"
        assert wrapped_pg.__cause__ is pg_exc
        assert wrapped_pg.context == {
            "engine": "postgres",
            "backend": "bridge",
            "native_code": "42P01",
        }

        neo_exc = FakeNeoError("Invalid input")
        wrapped_neo = wrap_driver_error(neo_exc, engine="neo4j", backend="bridge")
        assert wrapped_neo.__cause__ is neo_exc
        assert wrapped_neo.context["native_code"] == "Neo.ClientError.Statement.SyntaxError"

        msg_only = RuntimeError("ERROR: syntax error (SQLSTATE 42601)")
        assert extract_native_error_code(msg_only) == "42601"

        import traceback

        secret_err = RuntimeError("Connection failed for bolt://user:super_secret@host:7687")
        wrapped_secret = wrap_driver_error(secret_err, code="CONNECTION_FAILED")
        assert "native_code" not in wrapped_secret.context
        assert "super_secret" not in str(wrapped_secret.context)
        assert "super_secret" not in str(wrapped_secret)
        assert "super_secret" not in str(wrapped_secret.__cause__)
        assert "bolt://user:***@host:7687" in str(wrapped_secret)
        assert "bolt://user:***@host:7687" in str(wrapped_secret.__cause__)
        assert wrapped_secret.__cause__ is not secret_err
        assert wrapped_secret.__suppress_context__ is True
        assert str(wrapped_secret).startswith("[CONNECTION_FAILED] ")
        try:
            try:
                raise secret_err
            except RuntimeError as exc:
                err = wrap_driver_error(exc, code="CONNECTION_FAILED")
                raise err from err.__cause__
        except VoyagerError as raised_err:
            tb_text = "".join(traceback.format_exception(raised_err))
            assert "super_secret" not in tb_text
            assert "bolt://user:***@host:7687" in tb_text

        class CustomDriverError(Exception):
            def __init__(self, uri: str, code: int) -> None:
                super().__init__(uri)
                self.uri = uri
                self.code = code

            def __str__(self) -> str:
                return f"driver failed for {self.uri} (status={self.code})"

        custom_secret = CustomDriverError("postgresql://alice:super_secret@db:5432/app", 500)
        wrapped_custom = wrap_driver_error(custom_secret, code="CONNECTION_FAILED")
        assert wrapped_custom.__cause__ is not custom_secret
        assert wrapped_custom.__suppress_context__ is True
        assert "CustomDriverError" in str(wrapped_custom.__cause__)
        assert "super_secret" not in str(wrapped_custom.__cause__)
        assert "super_secret" not in "".join(traceback.format_exception(wrapped_custom))

    def test_redacts_shared_diamond_cause_and_context_and_bounds_deep_chains(self) -> None:
        from voyager_ogm.errors import wrap_driver_error

        def _walk_all_links(root: BaseException) -> list[BaseException]:
            seen: set[int] = set()
            out: list[BaseException] = []
            stack: list[BaseException] = [root]
            while stack:
                node = stack.pop()
                if id(node) in seen:
                    continue
                seen.add(id(node))
                out.append(node)
                if node.__cause__ is not None:
                    stack.append(node.__cause__)
                if node.__context__ is not None:
                    stack.append(node.__context__)
            return out

        secret = "super_secret_pw"

        # Diamond 1: standard Python `raise outer from shared` inside `except shared`.
        shared = RuntimeError(f"shared bolt://user:{secret}@host:7687/db")
        held_outer: RuntimeError
        try:
            try:
                raise shared
            except RuntimeError as caught:
                raise RuntimeError("outer failure") from caught
        except RuntimeError as outer:
            held_outer = outer
            wrapped = wrap_driver_error(outer, code="CONNECTION_FAILED")

        assert wrapped.__cause__ is not None
        assert wrapped.__cause__.__cause__ is wrapped.__cause__.__context__
        assert secret not in str(wrapped.__cause__.__context__)
        for node in _walk_all_links(wrapped):
            assert secret not in str(node)
            assert secret not in repr(getattr(node, "args", ()))
        # Caller exceptions are never mutated.
        assert secret in str(shared)
        assert held_outer.__cause__ is shared
        assert held_outer.__context__ is shared

        # Diamond 2: explicit diamond with __suppress_context__ = False.
        shared2 = RuntimeError(f"shared2 postgresql://alice:{secret}@db:5432/app")
        left = RuntimeError("left branch")
        left.__cause__ = shared2
        right = RuntimeError("right branch")
        right.__context__ = shared2
        top = RuntimeError("top failure")
        top.__cause__ = left
        top.__context__ = right
        top.__suppress_context__ = False

        wrapped2 = wrap_driver_error(top, code="CONNECTION_FAILED")
        for node in _walk_all_links(wrapped2):
            assert secret not in str(node)
            assert secret not in repr(getattr(node, "args", ()))
        assert secret in str(shared2)
        assert left.__cause__ is shared2
        assert right.__context__ is shared2

        # Cycle containing credentials: terminates cleanly and leaves no secret reachable.
        cyc_a = RuntimeError(f"cycle bolt://u:{secret}@host:7687")
        cyc_b = RuntimeError("cycle b")
        cyc_a.__cause__ = cyc_b
        cyc_b.__context__ = cyc_a
        wrapped_cyc = wrap_driver_error(cyc_a, code="CONNECTION_FAILED")
        for node in _walk_all_links(wrapped_cyc):
            assert secret not in str(node)
        assert cyc_a.__cause__ is cyc_b
        assert cyc_b.__context__ is cyc_a

        # Deep 1000-link chain: no RecursionError, truncated leaf marker, and no secret reachable.
        tail = RuntimeError(f"deepest bolt://u:{secret}@host:7687/db")
        cur: BaseException = tail
        for idx in range(1000):
            nxt = RuntimeError(f"link {idx}")
            nxt.__context__ = cur
            cur = nxt
        wrapped_deep = wrap_driver_error(cur, code="CONNECTION_FAILED")
        deep_nodes = _walk_all_links(wrapped_deep)
        assert len(deep_nodes) < 100
        for node in deep_nodes:
            assert secret not in str(node)
            assert secret not in repr(getattr(node, "args", ()))
        assert any("... 968 further links truncated" in str(node) for node in deep_nodes)
        assert secret in str(tail)

    def test_redacts_exception_groups_raising_str_falsy_bool_and_truncation_marker(self) -> None:
        import traceback

        from voyager_ogm.errors import wrap_driver_error

        def _walk_graph(root: BaseException) -> list[BaseException]:
            seen: set[int] = set()
            out: list[BaseException] = []
            stack: list[BaseException] = [root]
            while stack:
                node = stack.pop()
                if id(node) in seen:
                    continue
                seen.add(id(node))
                out.append(node)
                if node.__cause__ is not None:
                    stack.append(node.__cause__)
                if node.__context__ is not None:
                    stack.append(node.__context__)
                if isinstance(node, BaseExceptionGroup):
                    stack.extend(node.exceptions)
            return out

        secret = "group_secret_pw"

        # N1: ExceptionGroup with redactable child + nested group + custom unconstructible group.
        child_secret = RuntimeError(f"bolt://user:{secret}@host:7687/db")
        child_clean = ValueError("harmless child")
        eg = ExceptionGroup("batch failed", [child_clean, child_secret])
        wrapped_eg = wrap_driver_error(eg, code="EXECUTION_ERROR")
        tb_eg = "".join(traceback.format_exception(wrapped_eg))
        assert secret not in tb_eg
        assert isinstance(wrapped_eg.__cause__, ExceptionGroup)
        for node in _walk_graph(wrapped_eg):
            assert secret not in str(node)
            assert secret not in repr(getattr(node, "args", ()))
        assert secret in str(child_secret)

        # Clean ExceptionGroup preserves identity.
        clean_eg = ExceptionGroup("clean batch", [ValueError("ok")])
        wrapped_clean_eg = wrap_driver_error(clean_eg, code="EXECUTION_ERROR")
        assert wrapped_clean_eg.__cause__ is clean_eg

        # Custom group whose constructor rejects 2-arg rebuild falls back to stand-in group.
        class CustomGroup(ExceptionGroup):
            def __new__(cls, msg: str, excs: list[Exception], tag: str) -> CustomGroup:
                obj = super().__new__(cls, msg, excs)
                return obj

        custom_eg = CustomGroup("custom batch", [RuntimeError(f"neo4j://u:{secret}@h:7687")], "t")
        wrapped_custom_eg = wrap_driver_error(custom_eg, code="EXECUTION_ERROR")
        assert secret not in "".join(traceback.format_exception(wrapped_custom_eg))
        for node in _walk_graph(wrapped_custom_eg):
            assert secret not in str(node)
            assert secret not in repr(getattr(node, "args", ()))

        # N2: Raising __str__ must never replace wrap_driver_error with the __str__ failure.
        class RaisingStrError(Exception):
            def __str__(self) -> str:
                raise ValueError("boom in __str__")

        bad_str_plain = RaisingStrError()
        wrapped_bad_plain = wrap_driver_error(bad_str_plain, code="CONNECTION_FAILED")
        assert wrapped_bad_plain.code == "CONNECTION_FAILED"
        assert "RaisingStrError: <message unavailable>" in str(wrapped_bad_plain)

        # Session._record_native_failure also tolerates raising __str__ and MockBridge fallback redacts.
        from voyager_ogm import Session

        class _BadStrNative:
            def execute_sync(self, stmt: str, params: dict[str, object] | None = None) -> object:
                raise RaisingStrError()

            def close(self) -> None:
                return None

        mock_sess = Session("mock://")
        mock_sess._native_client = _BadStrNative()
        try:
            mock_sess.execute("RETURN 1")
        finally:
            mock_sess.close()

        class _LeakyNative:
            def execute_sync(self, stmt: str, params: dict[str, object] | None = None) -> object:
                raise RuntimeError(f"native err bolt://u:{secret}@h:7687")

            def close(self) -> None:
                return None

        no_fallback_sess = Session("mock://")
        no_fallback_sess._is_explicit_mock = False
        no_fallback_sess._native_client = _LeakyNative()
        try:
            with pytest.raises(RuntimeError) as no_fb_exc:
                no_fallback_sess.execute("RETURN 1")
            tb_no_fb = "".join(traceback.format_exception(no_fb_exc.value))
            assert secret not in str(no_fb_exc.value)
            assert secret not in tb_no_fb
        finally:
            no_fallback_sess.close()

        bad_str_secret = RaisingStrError(f"postgresql://alice:{secret}@db:5432/app")
        wrapped_bad_secret = wrap_driver_error(bad_str_secret, code="CONNECTION_FAILED")
        assert "RaisingStrError: <message unavailable>" in str(wrapped_bad_secret)
        assert secret not in "".join(traceback.format_exception(wrapped_bad_secret))
        for node in _walk_graph(wrapped_bad_secret):
            assert secret not in repr(getattr(node, "args", ()))

        # N3: Falsy __bool__ exception preserves its redacted chain instead of dropping it.
        class FalsyError(Exception):
            def __bool__(self) -> bool:
                return False

        falsy_outer = FalsyError("outer")
        falsy_outer.__context__ = RuntimeError(f"inner bolt://u:{secret}@host:7687")
        wrapped_falsy = wrap_driver_error(falsy_outer, code="CONNECTION_FAILED")
        assert isinstance(wrapped_falsy.__cause__, FalsyError)
        assert wrapped_falsy.__cause__.__context__ is not None
        assert "bolt://u:***@host:7687" in str(wrapped_falsy.__cause__.__context__)
        assert secret not in "".join(traceback.format_exception(wrapped_falsy))

        # N4: Exact 32-link clean chain preserves identity; 33-link chain appends truncation leaf.
        leaf_32 = RuntimeError("leaf 32")
        head_32: BaseException = leaf_32
        for idx in range(32):
            nxt = RuntimeError(f"step {idx}")
            nxt.__context__ = head_32
            head_32 = nxt
        wrapped_32 = wrap_driver_error(head_32, code="EXECUTION_ERROR")
        assert wrapped_32.__cause__ is head_32

        leaf_33 = RuntimeError(f"leaf 33 bolt://u:{secret}@host:7687")
        head_33: BaseException = leaf_33
        for idx in range(33):
            nxt = RuntimeError(f"step {idx}")
            nxt.__context__ = head_33
            head_33 = nxt
        wrapped_33 = wrap_driver_error(head_33, code="EXECUTION_ERROR")
        nodes_33 = _walk_graph(wrapped_33)
        assert secret not in "".join(traceback.format_exception(wrapped_33))
        assert any("... 1 further links truncated" in str(node) for node in nodes_33)

    def test_extract_native_error_code_rejects_false_positives(self) -> None:
        from voyager_ogm.errors import extract_native_error_code, wrap_driver_error

        class FakeDriverError(Exception):
            def __init__(self, msg: str, code: str) -> None:
                super().__init__(msg)
                self.code = code

        assert extract_native_error_code(FakeDriverError("err", "E1234")) is None
        assert extract_native_error_code(FakeDriverError("err", "EXECUTION_ERROR")) is None
        assert extract_native_error_code(VoyagerError("boom", code="EXECUTION_ERROR")) is None
        assert extract_native_error_code(RuntimeError("Neo.A.B")) is None

        wrapped_voyager = wrap_driver_error(
            VoyagerError("boom", code="EXECUTION_ERROR"),
            code="SCHEMA_ERROR",
            engine="neo4j",
        )
        assert "native_code" not in wrapped_voyager.context

    def test_native_pyo3_net_error_preserves_code_and_context(self) -> None:
        from voyager_ogm import NativeClient

        with pytest.raises(VoyagerError) as exc_info:
            NativeClient("not-a-valid-uri://user:s3cr3t@host")
        err = exc_info.value
        assert isinstance(err, ValueError)
        assert err.code == "INVALID_URI"
        assert err.severity == "error"
        assert err.context.get("backend") == "native"
        assert "s3cr3t" not in str(err.context)
        assert "s3cr3t" not in str(err)

        # Username shaped like Neo.A.B must not be misclassified as native_code.
        with pytest.raises(VoyagerError) as neo_user_exc:
            NativeClient("bolt://Neo.A.B:pw@[::1")
        assert neo_user_exc.value.code == "INVALID_URI"
        assert "native_code" not in neo_user_exc.value.context
        assert "pw" not in str(neo_user_exc.value)

    def test_native_client_methods_raise_coded_voyager_error_without_secrets(self) -> None:
        import asyncio

        from voyager_ogm import NativeClient

        client = NativeClient("bolt://u:secret@127.0.0.1:1")

        for call in (
            lambda: client.execute_sync("RETURN 1"),
            lambda: client.execute_arrow_sync("RETURN 1"),
            lambda: client.ping_sync(),
            lambda: client.begin_transaction_sync(),
            lambda: client.protocol_version_sync(),
        ):
            with pytest.raises(VoyagerError) as exc_info:
                call()
            err = exc_info.value
            assert isinstance(err, ValueError)
            # Port 1 is refused on Linux/macOS but can time out on Windows runners.
            assert err.code in {"CONNECTION_FAILED", "TIMEOUT"}
            assert err.context.get("backend") == "native"
            assert "secret" not in str(err)
            assert "secret" not in str(err.context)

        async def _check_async() -> None:
            for coro in (
                client.execute("RETURN 1"),
                client.execute_arrow("RETURN 1"),
                client.ping(),
                client.begin_transaction(),
            ):
                with pytest.raises(VoyagerError) as exc_info:
                    await coro
                err = exc_info.value
                assert isinstance(err, ValueError)
                assert err.code in {"CONNECTION_FAILED", "TIMEOUT"}
                assert err.context.get("backend") == "native"
                assert "secret" not in str(err)
                assert "secret" not in str(err.context)

        asyncio.run(_check_async())

    def test_uri_redaction_ignores_non_uri_schemes(self) -> None:
        from voyager_ogm.bridges.base import mask_uri_password
        from voyager_ogm.errors import _redact_uri_credentials, wrap_driver_error

        assert _redact_uri_credentials("ratio a://b:c@d") == "ratio a://b:c@d"
        assert _redact_uri_credentials("not_bolt://u:secret@h") == "not_bolt://u:secret@h"
        assert (
            _redact_uri_credentials("not_bolt://h?password=secret")
            == "not_bolt://h?password=secret"
        )
        assert (
            _redact_uri_credentials("fail bolt://u:secret@host:7687/db")
            == "fail bolt://u:***@host:7687/db"
        )
        assert (
            _redact_uri_credentials("fail postgresql+ssc://u:secret@host:5432/db")
            == "fail postgresql+ssc://u:***@host:5432/db"
        )
        assert (
            _redact_uri_credentials("fail valkeys://u:secret@host:6379")
            == "fail valkeys://u:***@host:6379"
        )
        assert (
            _redact_uri_credentials(
                "fail postgresql://alice@db:5432/app?password=secret&sslmode=require"
            )
            == "fail postgresql://alice@db:5432/app?password=***&sslmode=require"
        )
        assert (
            _redact_uri_credentials("fail falkordb://127.0.0.1:6379?token=tok123&db=0")
            == "fail falkordb://127.0.0.1:6379?token=***&db=0"
        )
        wrapped_qp = wrap_driver_error(
            RuntimeError("connect falkordb://127.0.0.1:6379?password=secret_qp"),
            code="CONNECTION_FAILED",
        )
        assert "secret_qp" not in str(wrapped_qp)
        assert "secret_qp" not in str(wrapped_qp.__cause__)
        assert (
            mask_uri_password("falkordb://127.0.0.1:6379?password=secret_qp&db=0")
            == "falkordb://127.0.0.1:6379?password=***&db=0"
        )

    def test_libpq_dsn_redaction_scoped_to_connection_errors_and_mask_uri_password(self) -> None:
        import traceback
        from unittest import mock

        from voyager_ogm import Session
        from voyager_ogm.bridges.base import mask_uri_password
        from voyager_ogm.errors import wrap_driver_error

        # mask_uri_password redacts libpq key/value DSNs (unquoted and quoted)
        assert (
            mask_uri_password("host=db.local port=5432 user=alice password=super_secret dbname=app")
            == "host=db.local port=5432 user=alice password=*** dbname=app"
        )
        assert (
            mask_uri_password("user='alice' password='my secret pw' host=db.local sslmode=require")
            == "user='alice' password=*** host=db.local sslmode=require"
        )

        # Cypher/SQL query text containing "password = $x" is untouched everywhere
        cypher_query = "MATCH (u:User) WHERE u.password = $x RETURN u"
        sql_query = "SELECT * FROM users WHERE password = $x"
        assert mask_uri_password(cypher_query) == cypher_query
        assert mask_uri_password(sql_query) == sql_query

        # Driver connection error redacts libpq key/value DSN
        conn_exc = wrap_driver_error(
            RuntimeError(
                "could not connect: host=db.local user=alice password=dsn_secret dbname=v"
            ),
            code="CONNECTION_FAILED",
            engine="postgres",
        )
        assert "dsn_secret" not in str(conn_exc)
        assert "dsn_secret" not in str(conn_exc.__cause__)
        assert "password=***" in str(conn_exc)
        assert "dsn_secret" not in "".join(traceback.format_exception(conn_exc))

        # Constructor wrap redacts libpq key/value DSN
        with mock.patch(
            "voyager_ogm.session.create_bridge",
            side_effect=RuntimeError("bad dsn: host=db.local user=alice password=ctor_secret"),
        ):
            with pytest.raises(VoyagerError) as ctor_exc:
                Session("postgresql://u:pw@127.0.0.1:5432/app", backend="bridge")
        assert "ctor_secret" not in str(ctor_exc.value)
        assert "ctor_secret" not in str(ctor_exc.value.__cause__)
        assert "password=***" in str(ctor_exc.value)

        # Query execution errors never redact generic query text
        exec_cypher = wrap_driver_error(
            RuntimeError(f"Syntax error in: {cypher_query}"),
            code="EXECUTION_ERROR",
        )
        assert cypher_query in str(exec_cypher)
        exec_sql = wrap_driver_error(
            RuntimeError(f"Syntax error in: {sql_query}"),
            code="EXECUTION_ERROR",
        )
        assert sql_query in str(exec_sql)
        exec_kv_query = wrap_driver_error(
            RuntimeError("Query failed: host=a user=b password=literal_in_query"),
            code="EXECUTION_ERROR",
        )
        assert "password=literal_in_query" in str(exec_kv_query)

    def test_point_missing_coordinates_raises_coded_voyager_error(self) -> None:
        from voyager_ogm import Point

        for bad_call in (
            lambda: Point(),
            lambda: Point(x=1.0),
            lambda: Point(latitude=10.0),
            lambda: Point(longitude=10.0),
        ):
            with pytest.raises(VoyagerError) as exc_info:
                bad_call()
            err = exc_info.value
            assert isinstance(err, ValueError)
            assert err.code == "MISSING_COORDINATES"
            assert err.cause_kind == "user"

    def test_voyager_error_cause_kind_getter(self) -> None:
        assert VoyagerError("plain").cause_kind is None
        assert VoyagerError("unknown", code="NO_SUCH_CODE").cause_kind is None
        assert VoyagerError("spec", code="INVALID_SPEC").cause_kind == "user"
        assert VoyagerError("path", code="INVALID_PATH").cause_kind == "user"
        assert VoyagerError("conn", code="CONNECTION_FAILED").cause_kind == "transient"
        assert VoyagerError("tls", code="TLS_ERROR").cause_kind == "user"
        assert VoyagerError("internal", code="INTERNAL_ERROR").cause_kind == "voyager"
        assert SchemaValidationError("bad").cause_kind == "user"
        assert FieldConstraintError("Person", "age", "ge", -1).cause_kind == "user"
        assert VoyagerError("duck", code="DUCKDB_MULTISTATEMENT_PARAMS").cause_kind == "engine"

    def test_unsupported_dialect_lists_all_dialects_and_preserves_duck_pgq(self) -> None:
        from voyager_ogm import Query

        with pytest.raises(VoyagerError) as exc_info:
            Query().compile("mongodb")
        msg = str(exc_info.value)
        for name in ("cypher", "falkordb", "age", "iso_gql", "sql_pgq", "duck_pgq"):
            assert name in msg

        spec = {
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "linear_clauses": [["let", "threshold", ["lit", 30]]],
            "projections": [["field", "p", "name", None]],
        }
        with pytest.raises(VoyagerError) as duck_exc:
            compile_query_from_spec(spec, dialect="duck_pgq")
        assert duck_exc.value.code == "UNSUPPORTED_FEATURE"
        assert "Dialect 'duck_pgq' does not support feature" in str(duck_exc.value)

    def test_query_compile_routes_emitter_errors_through_voyager_error(self) -> None:
        from voyager_ogm import Node, Query

        class _PersonCompile(Node):
            name: str

        p = _PersonCompile.alias("p")
        with pytest.raises(VoyagerError) as exc_info:
            Query().match(p).let_("x", 1).return_(p.name).compile("duck_pgq")
        err = exc_info.value
        assert isinstance(err, ValueError)
        assert err.code == "UNSUPPORTED_FEATURE"
        assert err.cause_kind == "engine"
        assert "Dialect 'duck_pgq' does not support feature" in str(err)

    def test_native_session_init_preserves_code_and_runtime_error_compat(self) -> None:
        import traceback
        from unittest import mock

        from voyager_ogm import Session
        from voyager_ogm.errors import VoyagerRuntimeError

        secret = "native_init_secret_pw"
        with pytest.raises(RuntimeError) as exc_info:
            Session(f"mysql://u:{secret}@127.0.0.1:3306/db", backend="native")
        err = exc_info.value
        assert isinstance(err, VoyagerRuntimeError)
        assert isinstance(err, VoyagerError)
        assert isinstance(err, RuntimeError)
        assert err.code == "INVALID_URI"
        assert err.cause_kind == "user"
        assert err.context.get("backend") == "native"
        assert secret not in str(err)
        assert secret not in str(err.__cause__)
        assert secret not in "".join(traceback.format_exception(err))

        # Also check non-VoyagerError native init exceptions with URI credentials
        raw_err = RuntimeError(f"connection refused on bolt://u:{secret}@127.0.0.1:7687")
        with mock.patch("voyager_ogm._voyager_rs.NativeClient", side_effect=raw_err):
            with pytest.raises(RuntimeError) as mock_exc:
                Session("bolt://127.0.0.1:7687", backend="native")
        m_err = mock_exc.value
        assert isinstance(m_err, VoyagerError)
        assert m_err.code == "CONNECTION_FAILED"
        assert m_err.cause_kind == "transient"
        assert secret not in str(m_err)
        assert secret not in str(m_err.__cause__)
        assert secret not in "".join(traceback.format_exception(m_err))

    def test_remote_create_bridge_driver_value_error_gets_invalid_uri_while_voyager_validation_stays_plain(
        self,
    ) -> None:
        from unittest import mock

        from voyager_ogm import Session
        from voyager_ogm.bridge import validate_graph_name

        # Driver-originated ValueError from FalkorDB.from_url / urlsplit gets coded INVALID_URI
        with pytest.raises(VoyagerError) as falkor_exc:
            Session("falkordb://u:secret_pw@127.0.0.1:notaport", backend="bridge")
        assert isinstance(falkor_exc.value, ValueError)
        assert falkor_exc.value.code == "INVALID_URI"
        assert falkor_exc.value.cause_kind == "user"
        assert "secret_pw" not in str(falkor_exc.value)

        with pytest.raises(VoyagerError) as bolt_exc:
            Session("bolt://u:secret_pw@[::1", backend="bridge")
        assert bolt_exc.value.code == "INVALID_URI"
        assert bolt_exc.value.cause_kind == "user"
        assert "secret_pw" not in str(bolt_exc.value)

        # Injected ValueError from a remote driver constructor also maps to INVALID_URI
        with mock.patch(
            "voyager_ogm.session.create_bridge",
            side_effect=ValueError("invalid uri bolt://u:secret_pw@127.0.0.1:bad"),
        ):
            with pytest.raises(VoyagerError) as inj_exc:
                Session("bolt://u:secret_pw@127.0.0.1:7687", backend="bridge")
        assert inj_exc.value.code == "INVALID_URI"
        assert inj_exc.value.cause_kind == "user"
        assert "secret_pw" not in str(inj_exc.value)
        assert "secret_pw" not in str(inj_exc.value.__cause__)

        # Voyager input validation raises coded VoyagerInputValueError (subclasses VoyagerError and ValueError)
        from voyager_ogm import VoyagerInputValueError

        with pytest.raises(VoyagerInputValueError, match="Invalid graph name") as gn_exc:
            Session("bolt://127.0.0.1:7687", backend="bridge", graph_name="bad-name!")
        assert isinstance(gn_exc.value, VoyagerError)
        assert isinstance(gn_exc.value, ValueError)
        assert gn_exc.value.code == "INVALID_INPUT"
        assert gn_exc.value.cause_kind == "user"

        with pytest.raises(VoyagerInputValueError, match="Invalid graph name") as direct_gn_exc:
            validate_graph_name("bad-name!")
        assert isinstance(direct_gn_exc.value, VoyagerError)
        assert direct_gn_exc.value.code == "INVALID_INPUT"
        assert direct_gn_exc.value.cause_kind == "user"

        with pytest.raises(
            VoyagerInputValueError, match="No bridge available for URI"
        ) as scheme_exc:
            Session("mysql://u:secret_pw@127.0.0.1:3306/db", backend="bridge")
        assert isinstance(scheme_exc.value, VoyagerError)
        assert scheme_exc.value.code == "INVALID_INPUT"
        assert scheme_exc.value.cause_kind == "user"

        with pytest.raises(VoyagerInputValueError, match="Invalid connection URI") as no_scheme_exc:
            Session("not-a-uri", backend="bridge")
        assert isinstance(no_scheme_exc.value, VoyagerError)
        assert no_scheme_exc.value.code == "INVALID_INPUT"
        assert no_scheme_exc.value.cause_kind == "user"

    def test_session_auto_fallback_wraps_driver_error_and_omits_traceback_at_warning(
        self, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import asyncio
        import logging
        from typing import Any

        import neo4j.exceptions
        from voyager_ogm import AsyncSession, Session
        from voyager_ogm.bridge import AsyncDatabaseBridge, DatabaseBridge

        class _FailingNativeClient:
            def __init__(self, *_args: Any, **_kwargs: Any) -> None:
                return None

            def execute_sync(self, *_args: Any, **_kwargs: Any) -> Any:
                raise VoyagerError(
                    "native connect failed bolt://user:super_secret@127.0.0.1:7687",
                    code="CONNECTION_FAILED",
                )

            async def execute(self, *_args: Any, **_kwargs: Any) -> Any:
                raise VoyagerError(
                    "native connect failed bolt://user:super_secret@127.0.0.1:7687",
                    code="CONNECTION_FAILED",
                )

            def close(self) -> None:
                return None

        class _FailingSyncBridge(DatabaseBridge):
            def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                raise neo4j.exceptions.ServiceUnavailable(
                    "Couldn't connect to bolt://user:super_secret@127.0.0.1:7687"
                )

            def begin_transaction(self) -> Any:
                raise NotImplementedError

            def close(self) -> None:
                return None

        class _FailingAsyncBridge(AsyncDatabaseBridge):
            async def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                raise neo4j.exceptions.ServiceUnavailable(
                    "Couldn't connect to bolt://user:super_secret@127.0.0.1:7687"
                )

            async def begin_transaction(self) -> Any:
                raise NotImplementedError

            async def close(self) -> None:
                return None

        monkeypatch.setattr("voyager_ogm._voyager_rs.NativeClient", _FailingNativeClient)
        monkeypatch.setattr(
            "voyager_ogm.session.create_bridge",
            lambda _uri, is_async=False, **_kw: (
                _FailingAsyncBridge() if is_async else _FailingSyncBridge()
            ),
        )

        with caplog.at_level(logging.WARNING, logger="voyager_ogm.session"):
            session = Session("bolt://user:super_secret@127.0.0.1:7687")
            try:
                with pytest.raises(VoyagerError) as exc_info:
                    session.execute("RETURN 1")
            finally:
                session.close()

        err = exc_info.value
        assert err.code == "CONNECTION_FAILED"
        assert err.cause_kind == "transient"
        assert err.context.get("engine") == "neo4j"
        assert err.context.get("backend") == "bridge"
        assert err.__cause__ is not None
        assert "super_secret" not in str(err)
        assert "super_secret" not in str(err.__cause__)
        warning_records = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert warning_records
        assert all(r.exc_info is None for r in warning_records)

        async def _check_async_fallback() -> None:
            async_session = AsyncSession("bolt://user:super_secret@127.0.0.1:7687")
            try:
                with pytest.raises(VoyagerError) as async_exc:
                    await async_session.execute("RETURN 1")
                assert async_exc.value.code == "CONNECTION_FAILED"
                assert async_exc.value.context.get("engine") == "neo4j"
                assert async_exc.value.context.get("backend") == "bridge"
                assert async_exc.value.__cause__ is not None
                assert "super_secret" not in str(async_exc.value)
            finally:
                await async_session.close()

        asyncio.run(_check_async_fallback())

    def test_embedded_duckdb_uri_preserves_duckdb_error_subclasses(self) -> None:
        import asyncio

        duckdb = pytest.importorskip("duckdb")
        from voyager_ogm import AsyncSession, Session

        with Session("duckdb://:memory:") as session:
            assert session.backend == "bridge"
            assert session.native_client is None
            with pytest.raises(duckdb.CatalogException) as exc_info:
                session.execute("SELECT * FROM does_not_exist_486")
            assert not isinstance(exc_info.value, VoyagerError)

            with pytest.raises(VoyagerError) as multi_exc:
                session.execute("CREATE TABLE t486 AS SELECT $v AS x; SELECT * FROM t486", {"v": 1})
            assert multi_exc.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"

        async def _check_async() -> None:
            async with AsyncSession("duckdb://:memory:") as async_session:
                assert async_session.backend == "bridge"
                assert async_session.native_client is None
                with pytest.raises(duckdb.CatalogException) as async_exc:
                    await async_session.execute("SELECT * FROM does_not_exist_486")
                assert not isinstance(async_exc.value, VoyagerError)

                with pytest.raises(VoyagerError) as async_multi:
                    await async_session.execute(
                        "CREATE TABLE t486_a AS SELECT $v AS x; SELECT * FROM t486_a",
                        {"v": 1},
                    )
                assert async_multi.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"

        asyncio.run(_check_async())

    @pytest.mark.parametrize(
        ("exc_factory", "expected_code"),
        [
            (lambda: type("AuthError", (Exception,), {})("bad creds"), "AUTHENTICATION_FAILED"),
            (
                lambda: __import__(
                    "redis.exceptions", fromlist=["AuthenticationError"]
                ).AuthenticationError("WRONGPASS"),
                "AUTHENTICATION_FAILED",
            ),
            (
                lambda: type("PoolTimeout", (Exception,), {})("pool exhausted"),
                "POOL_EXHAUSTED",
            ),
            (lambda: TimeoutError("timed out"), "TIMEOUT"),
            (
                lambda: __import__("psycopg.errors", fromlist=["QueryCanceled"]).QueryCanceled(
                    "canceling statement due to statement timeout"
                ),
                "TIMEOUT",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["ConnectionTimeout"]
                ).ConnectionTimeout("timeout expired"),
                "TIMEOUT",
            ),
            (lambda: type("SSLError", (Exception,), {})("tls handshake failed"), "TLS_ERROR"),
            (
                lambda: __import__("ssl").SSLError("TLS handshake failed"),
                "TLS_ERROR",
            ),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    "SSL error: certificate verify failed (unable to get local issuer certificate)"
                ),
                "TLS_ERROR",
            ),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    "SSL SYSCALL error: EOF detected"
                ),
                "TLS_ERROR",
            ),
            (lambda: RuntimeError("certificate verify failed"), "TLS_ERROR"),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    'connection to server at "db.internal", port 5432 failed: SSL error: tlsv1 alert'
                ),
                "TLS_ERROR",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["DeadlockDetected"]
                ).DeadlockDetected("deadlock detected"),
                "EXECUTION_ERROR",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["SerializationFailure"]
                ).SerializationFailure("could not serialize access"),
                "EXECUTION_ERROR",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["InFailedSqlTransaction"]
                ).InFailedSqlTransaction("current transaction is aborted"),
                "TRANSACTION_ERROR",
            ),
            (lambda: RuntimeError("transaction is aborted; roll back"), "TRANSACTION_ERROR"),
            (lambda: ValueError("Cannot commit inactive transaction"), "TRANSACTION_ERROR"),
            (
                lambda: __import__(
                    "voyager_ogm", fromlist=["VoyagerTransactionError"]
                ).VoyagerTransactionError("Transaction is not active"),
                "TRANSACTION_ERROR",
            ),
            (
                lambda: __import__(
                    "neo4j.exceptions", fromlist=["CypherSyntaxError"]
                ).CypherSyntaxError("Invalid input"),
                "INVALID_CLAUSE",
            ),
            (
                lambda: __import__("neo4j.exceptions", fromlist=["ClientError"]).ClientError(
                    "Neo.ClientError.Statement.SemanticError: bad"
                ),
                "INVALID_SPEC",
            ),
            (
                lambda: __import__("psycopg.errors", fromlist=["UndefinedTable"]).UndefinedTable(
                    'relation "person" does not exist'
                ),
                "UNKNOWN_NODE_LABEL",
            ),
            (
                lambda: __import__("psycopg.errors", fromlist=["InvalidPassword"]).InvalidPassword(
                    'password authentication failed for user "alice"'
                ),
                "AUTHENTICATION_FAILED",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["InvalidAuthorizationSpecification"]
                ).InvalidAuthorizationSpecification('role "alice" does not exist'),
                "AUTHENTICATION_FAILED",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["InvalidCatalogName"]
                ).InvalidCatalogName('database "vog" does not exist'),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    'connection to server at "h", port 5432 failed: FATAL: role "alice" does not exist'
                ),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    'connection to server at "h", port 5432 failed: FATAL: database "vog" does not exist'
                ),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__(
                    "neo4j.exceptions", fromlist=["ServiceUnavailable"]
                ).ServiceUnavailable("Cannot resolve host 'db.internal' does not exist"),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__(
                    "neo4j.exceptions", fromlist=["ServiceUnavailable"]
                ).ServiceUnavailable("Couldn't connect"),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__("neo4j.exceptions", fromlist=["SessionExpired"]).SessionExpired(
                    "defunct connection"
                ),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__(
                    "redis.exceptions", fromlist=["ConnectionError"]
                ).ConnectionError("Error 111 connecting"),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    'connection to server at "127.0.0.1", port 1 failed'
                ),
                "CONNECTION_FAILED",
            ),
            (
                lambda: __import__("psycopg", fromlist=["OperationalError"]).OperationalError(
                    "unexpected server state"
                ),
                "EXECUTION_ERROR",
            ),
        ],
        ids=[
            "auth-error-class",
            "redis-wrongpass",
            "pool-timeout-class",
            "stdlib-timeout",
            "pg-query-canceled",
            "pg-connection-timeout",
            "ssl-error-class",
            "stdlib-ssl-error",
            "pg-op-ssl-error-cert",
            "pg-op-ssl-syscall",
            "runtime-cert-verify-failed",
            "pg-op-connect-ssl-error",
            "pg-deadlock-detected",
            "pg-serialization-failure",
            "pg-in-failed-tx",
            "runtime-tx-aborted",
            "value-inactive-tx",
            "voyager-tx-error",
            "neo4j-cypher-syntax",
            "neo4j-semantic-error",
            "pg-undefined-table",
            "pg-invalid-password",
            "pg-invalid-authz",
            "pg-invalid-catalog",
            "pg-op-fatal-role",
            "pg-op-fatal-db",
            "neo4j-resolve-host",
            "neo4j-couldnt-connect",
            "neo4j-session-expired",
            "redis-connection-error",
            "pg-op-connection-refused",
            "pg-op-unexpected-state",
        ],
    )
    def test_fallback_classifier_maps_driver_exceptions(
        self, exc_factory: Callable[[], Exception], expected_code: str
    ) -> None:
        from voyager_ogm.session import _classify_fallback_bridge_error

        exc = exc_factory()
        assert _classify_fallback_bridge_error(exc) == expected_code, f"{type(exc).__name__}: {exc}"

    def test_fallback_bridge_propagates_type_and_value_errors(self) -> None:
        from typing import Any

        from voyager_ogm import MockBridge, Session

        class _BadParamBridge(MockBridge):
            def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                if statement == "TYPE":
                    raise TypeError("parameters must be a dict")
                raise ValueError("parameter cannot be NaN")

        sess = Session("mock://")
        sess._bridge = _BadParamBridge()
        sess._circuit_router.trip()
        try:
            with pytest.raises(TypeError, match="parameters must be a dict") as te:
                sess.execute("TYPE")
            assert not isinstance(te.value, VoyagerError)
            with pytest.raises(ValueError, match="parameter cannot be NaN") as ve:
                sess.execute("VAL")
            assert not isinstance(ve.value, VoyagerError)
        finally:
            sess.close()

    def test_async_deferred_warnings_gather_create_task_error_and_cancel(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import asyncio
        from typing import Any

        import duckdb
        from voyager_ogm import AsyncSession, VoyagerValueWarning
        from voyager_ogm.bridge import AsyncDuckDbBridge

        statement = "SELECT union_value(num := 2)::UNION(num INT, str VARCHAR) AS u"

        async def _run() -> None:
            con = duckdb.connect(":memory:")
            session = AsyncSession(bridge=AsyncDuckDbBridge(con), dialect="duck_pgq")
            try:
                # 1. asyncio.gather points at this caller frame, not asyncio/events.py
                with warnings.catch_warnings(record=True) as gather_caught:
                    warnings.simplefilter("always")
                    res = await asyncio.gather(session.execute_to_polars(statement))
                assert len(res) == 1
                assert len(gather_caught) == 1
                assert gather_caught[0].category is VoyagerValueWarning
                assert Path(gather_caught[0].filename).resolve() == Path(__file__).resolve()
                assert "asyncio" not in gather_caught[0].filename

                # 2. asyncio.create_task points at this caller frame, not asyncio/events.py
                with warnings.catch_warnings(record=True) as task_caught:
                    warnings.simplefilter("always")
                    task = asyncio.create_task(session.execute_to_polars(statement))
                    await task
                assert len(task_caught) == 1
                assert Path(task_caught[0].filename).resolve() == Path(__file__).resolve()
                assert "asyncio" not in task_caught[0].filename

                # 3. Warnings emitted before an error in the worker still flush in finally
                def _warn_then_fail(_stmt: str, _params: Any = None) -> Any:
                    emit_warning("DUCKDB_UNION_POLARS_FALLBACK", "converted u", area="value")
                    raise RuntimeError("boom after warning")

                with monkeypatch.context() as mp:
                    mp.setattr(session._bridge.sync_bridge, "execute_to_polars", _warn_then_fail)
                    with warnings.catch_warnings(record=True) as err_caught:
                        warnings.simplefilter("always")
                        with pytest.raises(RuntimeError, match="boom after warning"):
                            await session.execute_to_polars(statement)
                    assert len(err_caught) == 1
                    assert "[DUCKDB_UNION_POLARS_FALLBACK]" in str(err_caught[0].message)

                # 4. Warnings emitted before task cancellation still flush in finally
                import threading

                warned_ev = threading.Event()
                release_ev = threading.Event()

                def _warn_then_wait(_stmt: str, _params: Any = None) -> Any:
                    emit_warning("DUCKDB_UNION_POLARS_FALLBACK", "converted u", area="value")
                    warned_ev.set()
                    release_ev.wait(timeout=2.0)
                    raise RuntimeError("unblocked")

                with monkeypatch.context() as mp:
                    mp.setattr(session._bridge.sync_bridge, "execute_to_polars", _warn_then_wait)
                    try:
                        with warnings.catch_warnings(record=True) as cancel_caught:
                            warnings.simplefilter("always")
                            c_task = asyncio.create_task(session.execute_to_polars(statement))
                            while not warned_ev.is_set():
                                await asyncio.sleep(0.01)
                            c_task.cancel()
                            with pytest.raises(asyncio.CancelledError):
                                await c_task
                        assert len(cancel_caught) == 1
                        assert "[DUCKDB_UNION_POLARS_FALLBACK]" in str(cancel_caught[0].message)
                    finally:
                        release_ev.set()
            finally:
                await session.close()
                con.close()

        asyncio.run(_run())

    def test_async_execute_to_polars_coroutine_introspection_and_async_mock(self) -> None:
        import asyncio
        import inspect
        import sys
        import unittest.mock as mock

        from voyager_ogm import AsyncSession, AsyncTransaction
        from voyager_ogm.bridges.duckdb import AsyncDuckDbBridge, AsyncDuckDbBridgeTransaction

        targets = (
            AsyncSession.execute_to_polars,
            AsyncTransaction.execute_to_polars,
            AsyncDuckDbBridge.execute_to_polars,
            AsyncDuckDbBridgeTransaction.execute_to_polars,
        )
        for fn in targets:
            if sys.version_info < (3, 12):
                assert asyncio.iscoroutinefunction(fn)
            else:
                assert inspect.iscoroutinefunction(fn)

        async def _check_mock() -> None:
            mock_session = mock.AsyncMock(spec=AsyncSession)
            assert isinstance(mock_session.execute_to_polars, mock.AsyncMock)
            await mock_session.execute_to_polars("RETURN 1")
            mock_session.execute_to_polars.assert_awaited_once_with("RETURN 1")

            mock_tx = mock.AsyncMock(spec=AsyncTransaction)
            assert isinstance(mock_tx.execute_to_polars, mock.AsyncMock)
            await mock_tx.execute_to_polars("RETURN 1")
            mock_tx.execute_to_polars.assert_awaited_once_with("RETURN 1")

        asyncio.run(_check_mock())

    def test_voyager_transaction_error_exported_stubbed_and_used_in_guards(self) -> None:
        from voyager_ogm import MockBridge, Session, VoyagerTransactionError
        from voyager_ogm.errors import VoyagerTransactionError as ErrorsTxErr

        assert VoyagerTransactionError is ErrorsTxErr
        assert "VoyagerTransactionError" in voyager_ogm.__all__
        assert "VoyagerTransactionError" in voyager_ogm.errors.__all__
        pyi_text = (
            REPO_ROOT / "packages" / "python" / "voyager_ogm" / "_voyager_rs.pyi"
        ).read_text("utf-8")
        assert "class VoyagerTransactionError(VoyagerError, RuntimeError):" in pyi_text

        with Session(MockBridge()) as session:
            tx = session.transaction()
            tx.commit()
            with pytest.raises(VoyagerTransactionError) as err_commit:
                tx.commit()
            assert isinstance(err_commit.value, VoyagerError)
            assert isinstance(err_commit.value, RuntimeError)
            assert isinstance(err_commit.value, ValueError)
            assert err_commit.value.code == "TRANSACTION_ERROR"

            with pytest.raises(VoyagerTransactionError) as err_exec:
                tx.execute("RETURN 1")
            assert err_exec.value.code == "TRANSACTION_ERROR"

    def test_bulk_unknown_dialect_memgraph_engine_cause_kind_and_constructor_wrap(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import asyncio
        import tomllib
        from typing import Any

        import neo4j.exceptions
        import psycopg
        from voyager_ogm import AsyncSession, Session
        from voyager_ogm._voyager_rs import NativeCircuitRouter, compile_bulk_create
        from voyager_ogm.bridge import DatabaseBridge

        # R9: bulk.rs uses canonical dialect list & message
        with pytest.raises(VoyagerError) as bulk_exc:
            compile_bulk_create("Person", ["name"], "batch", "row", "mongodb")
        assert bulk_exc.value.code == "UNSUPPORTED_DIALECT"
        bulk_msg = str(bulk_exc.value)
        assert "mongodb does not support" not in bulk_msg
        for canonical in ("cypher", "falkordb", "age", "iso_gql", "sql_pgq", "duck_pgq"):
            assert canonical in bulk_msg

        # R10: memgraph:// fallback reports engine='memgraph' with deterministic bridge failure
        class _FailingNativeMemgraph:
            def __init__(self, *_args: Any, **_kwargs: Any) -> None:
                return None

            def execute_sync(self, *_args: Any, **_kwargs: Any) -> Any:
                raise VoyagerError("connect failed", code="CONNECTION_FAILED")

            def close(self) -> None:
                return None

        class _FailingMemgraphBridge(DatabaseBridge):
            dialect = "memgraph"

            def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                raise neo4j.exceptions.ServiceUnavailable("Couldn't connect")

            def begin_transaction(self) -> Any:
                raise NotImplementedError

            def close(self) -> None:
                return None

        with monkeypatch.context() as mp:
            mp.setattr("voyager_ogm._voyager_rs.NativeClient", _FailingNativeMemgraph)
            mp.setattr(
                "voyager_ogm.session.create_bridge",
                lambda *_a, **_kw: _FailingMemgraphBridge(),
            )
            mg_sess = Session("memgraph://u:secret@127.0.0.1:7687")
            try:
                with pytest.raises(VoyagerError) as mg_exc:
                    mg_sess.execute("RETURN 1")
                assert mg_exc.value.code == "CONNECTION_FAILED"
                assert mg_exc.value.context.get("engine") == "memgraph"
                assert mg_exc.value.context.get("backend") == "bridge"
            finally:
                mg_sess.close()

        # R11: VoyagerError.cause_kind covers every DIAGNOSTIC_CODES entry
        data = tomllib.loads(
            (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")
        )
        expected_kinds = {entry["code"]: entry["cause_kind"] for entry in data["diagnostic"]}
        assert set(expected_kinds) == DIAGNOSTIC_CODES
        for code, expected_kind in expected_kinds.items():
            assert VoyagerError("msg", code=code).cause_kind == expected_kind

        # R6: semantic pattern mapping aligns with NativeCircuitRouter
        assert (
            NativeCircuitRouter.semantic_error_code('relation "person" does not exist')
            == "UNKNOWN_NODE_LABEL"
        )
        assert (
            NativeCircuitRouter.semantic_error_code("violates foreign key constraint")
            == "INCOMPATIBLE_ENDPOINTS"
        )
        assert (
            NativeCircuitRouter.semantic_error_code("violates unique constraint")
            == "PROPERTY_TYPE_MISMATCH"
        )
        assert "UNKNOWN_NODE_LABEL" not in CONFORMANCE_CODES

        # R13: constructor-time create_bridge failure wraps in VoyagerError with redaction
        pg_err = psycopg.OperationalError(
            "connection refused for postgresql://u:super_secret_pw@127.0.0.1:5432"
        )
        with monkeypatch.context() as mp:
            mp.setattr("psycopg.connect", lambda *_a, **_kw: (_ for _ in ()).throw(pg_err))
            with pytest.raises(VoyagerError) as pg_exc:
                Session("postgresql://u:super_secret_pw@127.0.0.1:5432")
            assert pg_exc.value.code == "CONNECTION_FAILED"
            assert pg_exc.value.cause_kind == "transient"
            assert pg_exc.value.context.get("engine") == "postgres"
            assert pg_exc.value.context.get("backend") == "bridge"
            assert pg_exc.value.__cause__ is not None
            assert "super_secret_pw" not in str(pg_exc.value)
            assert "super_secret_pw" not in str(pg_exc.value.__cause__)

            async def _check_async_pg() -> None:
                with pytest.raises(VoyagerError) as apg_exc:
                    AsyncSession("postgresql://u:super_secret_pw@127.0.0.1:5432")
                assert apg_exc.value.code == "CONNECTION_FAILED"
                assert "super_secret_pw" not in str(apg_exc.value)

            asyncio.run(_check_async_pg())

    def test_stop_iteration_passthrough_memgraph_tx_engine_ctor_bridge_and_context_redaction(
        self,
    ) -> None:
        import asyncio
        import traceback
        from typing import Any
        from unittest import mock

        from voyager_ogm import AsyncSession, MockBridge, Session, VoyagerTransactionError
        from voyager_ogm.bridges import create_bridge
        from voyager_ogm.bridges.neo4j import (
            AsyncNeo4jBoltBridge,
            AsyncNeo4jBoltTransaction,
            Neo4jBoltBridge,
            Neo4jBoltTransaction,
        )
        from voyager_ogm.errors import wrap_driver_error

        # N3: StopIteration and StopAsyncIteration pass through fallback wrapping untouched.
        class _StopBridge(MockBridge):
            def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                raise StopIteration("eof")

        sess = Session("mock://")
        sess._bridge = _StopBridge()
        sess._circuit_router.trip()
        try:
            with pytest.raises(StopIteration) as stop_exc:
                sess.execute("RETURN 1")
            assert not isinstance(stop_exc.value, VoyagerError)
        finally:
            sess.close()

        async def _check_async_stop() -> None:
            class _AsyncStopBridge:
                async def execute(
                    self, statement: str, parameters: dict[str, Any] | None = None
                ) -> list[dict[str, Any]]:
                    raise StopAsyncIteration("async-eof")

                async def close(self) -> None:
                    return None

            asess = AsyncSession("mock://")
            asess._bridge = _AsyncStopBridge()
            asess._circuit_router.trip()
            try:
                with pytest.raises(StopAsyncIteration) as astop_exc:
                    await asess.execute("RETURN 1")
                assert not isinstance(astop_exc.value, VoyagerError)
            finally:
                await asess.close()

        asyncio.run(_check_async_stop())

        # N7: Memgraph Bolt bridge and its transactions report engine="memgraph".
        class _FakeTx:
            def closed(self) -> bool:
                return False

            def commit(self) -> None:
                return None

            def rollback(self) -> None:
                return None

        class _FakeDriverSession:
            def begin_transaction(self) -> _FakeTx:
                return _FakeTx()

            def close(self) -> None:
                return None

        class _FakeSyncDriver:
            def session(self, **_kwargs: Any) -> _FakeDriverSession:
                return _FakeDriverSession()

            def close(self) -> None:
                return None

        with mock.patch("neo4j.GraphDatabase.driver", return_value=_FakeSyncDriver()):
            mg_bridge = create_bridge("memgraph://u:p@127.0.0.1:7687")
            assert isinstance(mg_bridge, Neo4jBoltBridge)
            assert mg_bridge.engine == "memgraph"
            mg_tx = mg_bridge.begin_transaction()
            assert isinstance(mg_tx, Neo4jBoltTransaction)
            with pytest.raises(VoyagerTransactionError) as sp_exc:
                mg_tx.savepoint("sp")
            assert sp_exc.value.context.get("engine") == "memgraph"
            mg_tx.rollback()

        # F3: directly constructed Neo4jBoltBridge + dialect="memgraph" reports engine="memgraph".
        direct_mg_bridge = Neo4jBoltBridge(_FakeSyncDriver())
        assert direct_mg_bridge.engine == "neo4j"
        direct_mg_sess = Session(bridge=direct_mg_bridge, dialect="memgraph")
        try:
            assert direct_mg_sess._fallback_engine_name(direct_mg_bridge) == "memgraph"
        finally:
            direct_mg_sess.close()

        async def _check_async_mg_tx() -> None:
            class _FakeAsyncSession:
                async def begin_transaction(self) -> _FakeTx:
                    return _FakeTx()

                async def close(self) -> None:
                    return None

            class _FakeAsyncDriver:
                def session(self, **_kwargs: Any) -> _FakeAsyncSession:
                    return _FakeAsyncSession()

                async def close(self) -> None:
                    return None

            with mock.patch("neo4j.AsyncGraphDatabase.driver", return_value=_FakeAsyncDriver()):
                amg_bridge = create_bridge("memgraph://u:p@127.0.0.1:7687", is_async=True)
                assert isinstance(amg_bridge, AsyncNeo4jBoltBridge)
                assert amg_bridge.engine == "memgraph"
                amg_tx = await amg_bridge.begin_transaction()
                assert isinstance(amg_tx, AsyncNeo4jBoltTransaction)
                with pytest.raises(VoyagerTransactionError) as asp_exc:
                    await amg_tx.savepoint("sp")
                assert asp_exc.value.context.get("engine") == "memgraph"

        asyncio.run(_check_async_mg_tx())

        # N9: backend="bridge" constructor wrapping + __context__ secret redaction.
        import psycopg

        secret = "super_secret_pw"
        raw_ctor = RuntimeError(f"failed to open bolt://user:{secret}@host:7687/db")
        for backend in ("auto", "bridge"):
            with mock.patch("voyager_ogm.session.create_bridge", side_effect=raw_ctor):
                with pytest.raises(VoyagerError) as ctor_exc:
                    Session("bolt://user:whatever@127.0.0.1:7687", backend=backend)
            out = ctor_exc.value
            assert secret not in str(out)
            assert secret not in str(out.__cause__)
            assert secret not in str(out.__context__)
            tb_text = "".join(traceback.format_exception(type(out), out, out.__traceback__))
            assert secret not in tb_text

        pg_ctor_err = psycopg.OperationalError(
            f"connection refused for postgresql://u:{secret}@127.0.0.1:5432"
        )
        with mock.patch("psycopg.connect", side_effect=pg_ctor_err):
            with pytest.raises(VoyagerError) as bridge_pg_exc:
                Session(f"postgresql://u:{secret}@127.0.0.1:5432", backend="bridge")
        assert bridge_pg_exc.value.code == "CONNECTION_FAILED"
        assert bridge_pg_exc.value.context.get("engine") == "postgres"
        assert bridge_pg_exc.value.context.get("backend") == "bridge"
        assert secret not in str(bridge_pg_exc.value)
        assert secret not in str(bridge_pg_exc.value.__cause__)
        assert secret not in str(bridge_pg_exc.value.__context__)

        inner_secret = RuntimeError(f"inner bolt://u:{secret}@host:7687")
        outer_plain = RuntimeError("outer failure without credentials")
        outer_plain.__context__ = inner_secret
        wrapped_chain = wrap_driver_error(outer_plain, code="CONNECTION_FAILED")
        assert secret not in str(wrapped_chain.__context__)
        assert secret not in str(wrapped_chain.__cause__)
        assert wrapped_chain.__cause__ is not None
        assert secret not in str(wrapped_chain.__cause__.__context__)
        assert secret not in "".join(traceback.format_exception(wrapped_chain))

        # N10: UNSUPPORTED_DIALECT includes context["reason"]
        from voyager_ogm import Query
        from voyager_ogm._voyager_rs import compile_bulk_create, compile_query_from_spec

        with pytest.raises(VoyagerError) as q_dialect_exc:
            Query().compile("mongodb")
        assert q_dialect_exc.value.code == "UNSUPPORTED_DIALECT"
        assert q_dialect_exc.value.context.get("reason") == "unknown_dialect"

        with pytest.raises(VoyagerError) as b_dialect_exc:
            compile_bulk_create("Person", ["name"], "batch", "row", "mongodb")
        assert b_dialect_exc.value.code == "UNSUPPORTED_DIALECT"
        assert b_dialect_exc.value.context.get("reason") == "unknown_dialect"

        with pytest.raises(VoyagerError) as s_dialect_exc:
            compile_query_from_spec(
                {
                    "spec_version": 1,
                    "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                    "projections": [["field", "p", "name", None]],
                },
                dialect="mongodb",
            )
        assert s_dialect_exc.value.code == "UNSUPPORTED_DIALECT"
        assert s_dialect_exc.value.context.get("reason") == "unknown_dialect"

    @pytest.mark.parametrize(
        ("surface", "dialect", "expected_reason"),
        [
            ("emit_table_ddl", "mongodb", "unknown_dialect"),
            ("emit_table_ddl", "cypher", "unsupported_feature"),
            ("emit_table_ddl", "gql", "unsupported_feature"),
            ("emit_table_ddl", "iso_gql", "unsupported_feature"),
            ("generate_table_ddl", "mongodb", "unknown_dialect"),
            ("generate_table_ddl", "cypher", "unsupported_feature"),
            ("generate_table_ddl", "gql", "unsupported_feature"),
            ("generate_table_ddl", "iso_gql", "unsupported_feature"),
            ("generate_index_ddl", "gql", "unsupported_feature"),
            ("generate_index_ddl", "iso_gql", "unsupported_feature"),
        ],
        ids=[
            "emit_table_ddl-mongodb",
            "emit_table_ddl-cypher",
            "emit_table_ddl-gql",
            "emit_table_ddl-iso_gql",
            "generate_table_ddl-mongodb",
            "generate_table_ddl-cypher",
            "generate_table_ddl-gql",
            "generate_table_ddl-iso_gql",
            "generate_index_ddl-gql",
            "generate_index_ddl-iso_gql",
        ],
    )
    def test_ddl_unsupported_dialect_context_reason(
        self, surface: str, dialect: str, expected_reason: str
    ) -> None:
        from voyager_ogm import Node
        from voyager_ogm._voyager_rs import emit_table_ddl
        from voyager_ogm.schema import SchemaManager

        class _F2DummyNode(Node):
            __label__ = "F2DummyNode"
            name: str

        with pytest.raises(NotImplementedError) as exc_info:
            if surface == "emit_table_ddl":
                emit_table_ddl([], [], dialect)
            elif surface == "generate_table_ddl":
                if dialect == "mongodb":
                    SchemaManager.generate_table_ddl(dialect=dialect)
                else:
                    SchemaManager.generate_table_ddl(_F2DummyNode, dialect=dialect)
            elif surface == "generate_index_ddl":
                SchemaManager.generate_index_ddl(_F2DummyNode, dialect=dialect)
            else:
                raise AssertionError(f"Unknown surface {surface}")
        assert getattr(exc_info.value, "code", None) == "UNSUPPORTED_DIALECT"
        assert getattr(exc_info.value, "context", None) == {"reason": expected_reason}

    @pytest.mark.parametrize(
        ("mode", "operation"),
        [
            ("sync", "execute"),
            ("sync", "execute_to_arrow"),
            ("sync", "execute_to_polars"),
            ("sync", "stream"),
            ("sync", "run_bulk"),
            ("async", "execute"),
            ("async", "execute_to_arrow"),
            ("async", "execute_to_polars"),
            ("async", "stream"),
            ("async", "run_bulk"),
        ],
        ids=[
            "sync-execute",
            "sync-execute_to_arrow",
            "sync-execute_to_polars",
            "sync-stream",
            "sync-run_bulk",
            "async-execute",
            "async-execute_to_arrow",
            "async-execute_to_polars",
            "async-stream",
            "async-run_bulk",
        ],
    )
    def test_pool_exhausted_enrichment_sync_and_async_redacts_and_codes(
        self, mode: str, operation: str
    ) -> None:
        import asyncio
        import traceback
        from unittest import mock

        from voyager_ogm import AsyncSession, Session, VoyagerError
        from voyager_ogm.ingestion import BulkIngestionPlan

        uri_secret = "S3cr3tUriPoolPw!"
        dsn_secret = "S3cr3tDsnPoolPw!"

        def _make_errors() -> list[tuple[str, Exception]]:
            return [
                (
                    uri_secret,
                    VoyagerError(
                        f"pool exhausted for bolt://alice:{uri_secret}@db.internal:7687/neo4j",
                        code="POOL_EXHAUSTED",
                    ),
                ),
                (
                    dsn_secret,
                    RuntimeError(
                        f"pool exhausted: host=db.internal port=5432 dbname=prod user=alice password={dsn_secret}"
                    ),
                ),
            ]

        def _make_plan() -> BulkIngestionPlan:
            return BulkIngestionPlan(
                statement="UNWIND $batch AS row RETURN row",
                total_records=1,
                batch_size=1,
                dialect="cypher",
                batches_data=[[{"x": 1}]],
            )

        def _assert_pool_error(
            err: VoyagerError,
            secret: str,
            sentinel_bridge: mock.MagicMock,
            sess: Session | AsyncSession,
        ) -> None:
            assert isinstance(err, ValueError)
            assert err.code == "POOL_EXHAUSTED"
            assert err.cause_kind == "transient"
            assert "1 active stream(s) open on this session" in str(err)
            assert "close open streams with a context manager or increase pool max_size" in str(err)
            assert err.__context__ is None
            assert err.__cause__ is not None
            cur: BaseException | None = err
            while cur is not None:
                assert secret not in str(cur)
                cur = cur.__cause__
            tb_text = "".join(traceback.format_exception(err))
            assert secret not in tb_text
            assert sentinel_bridge.method_calls == []
            assert sess._circuit_router.state == "closed"
            assert sess._circuit_router.consecutive_failures == 0

        if mode == "sync":
            for secret, raw_exc in _make_errors():
                fake_native = mock.MagicMock()
                fake_native.execute_sync.side_effect = raw_exc
                fake_native.execute_arrow_sync.side_effect = raw_exc
                fake_native.stream_sync.side_effect = raw_exc
                sentinel_bridge = mock.MagicMock()
                sess = Session("mock://")
                sess._native_client = fake_native
                sess._bridge = sentinel_bridge
                sess._requested_backend = "auto"
                sess._begin_stream()
                try:
                    with pytest.raises(VoyagerError) as exc_info:
                        if operation == "execute":
                            sess.execute("RETURN 1")
                        elif operation == "execute_to_arrow":
                            sess.execute_to_arrow("RETURN 1")
                        elif operation == "execute_to_polars":
                            sess.execute_to_polars("RETURN 1")
                        elif operation == "stream":
                            sess.stream("RETURN 1")
                        elif operation == "run_bulk":
                            sess.run_bulk(_make_plan())
                        else:
                            raise AssertionError(f"Unknown operation {operation}")
                    _assert_pool_error(exc_info.value, secret, sentinel_bridge, sess)
                finally:
                    sess.close()
            return

        async def _check_async() -> None:
            for secret, raw_exc in _make_errors():
                fake_native = mock.MagicMock()
                fake_native.execute = mock.AsyncMock(side_effect=raw_exc)
                fake_native.execute_arrow = mock.AsyncMock(side_effect=raw_exc)
                fake_native.stream = mock.AsyncMock(side_effect=raw_exc)
                sentinel_bridge = mock.MagicMock()
                sentinel_bridge.execute = mock.AsyncMock()
                sentinel_bridge.execute_to_arrow = mock.AsyncMock()
                sentinel_bridge.execute_to_polars = mock.AsyncMock()
                sentinel_bridge.execute_bulk = mock.AsyncMock()
                sentinel_bridge.stream = mock.AsyncMock()
                sentinel_bridge.close = mock.AsyncMock()
                asess = AsyncSession("mock://")
                asess._native_client = fake_native
                asess._bridge = sentinel_bridge
                asess._requested_backend = "auto"
                asess._begin_stream()
                try:
                    with pytest.raises(VoyagerError) as exc_info:
                        if operation == "execute":
                            await asess.execute("RETURN 1")
                        elif operation == "execute_to_arrow":
                            await asess.execute_to_arrow("RETURN 1")
                        elif operation == "execute_to_polars":
                            await asess.execute_to_polars("RETURN 1")
                        elif operation == "stream":
                            async with asess.stream("RETURN 1"):
                                pass
                        elif operation == "run_bulk":
                            await asess.run_bulk(_make_plan())
                        else:
                            raise AssertionError(f"Unknown operation {operation}")
                    _assert_pool_error(exc_info.value, secret, sentinel_bridge, asess)
                finally:
                    await asess.close()

        asyncio.run(_check_async())

    def test_record_native_failure_redacts_uri_and_dsn_logs(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        import logging

        from voyager_ogm import Session, VoyagerError

        uri_secret = "S3cr3tLogUriPw!"
        dsn_secret = "S3cr3tLogDsnPw!"
        sess = Session("mock://")
        try:
            with caplog.at_level(logging.DEBUG, logger="voyager_ogm.session"):
                sess._record_native_failure(
                    VoyagerError(
                        f"connect failed: bolt://alice:{uri_secret}@db.internal:7687/neo4j",
                        code="CONNECTION_FAILED",
                    )
                )
                sess._record_native_failure(
                    RuntimeError(
                        f"probe failed: host=db.internal port=5432 dbname=prod user=alice password={dsn_secret}"
                    )
                )
            assert len(caplog.records) >= 2
            assert any(r.levelno == logging.WARNING for r in caplog.records)
            assert any(r.levelno == logging.DEBUG for r in caplog.records)
            assert uri_secret not in caplog.text
            assert dsn_secret not in caplog.text
            for record in caplog.records:
                msg = record.getMessage()
                assert uri_secret not in msg
                assert dsn_secret not in msg
        finally:
            sess.close()

    def test_native_fallback_unavailable_redacts_non_voyager_dsn(self) -> None:
        import traceback

        import psycopg
        from voyager_ogm import Session

        dsn_secret = "S3cr3tUnavailableDsnPw!"

        class _LeakyPgNative:
            def execute_sync(self, stmt: str, params: dict[str, object] | None = None) -> object:
                raise psycopg.OperationalError(
                    f"connection failed: host=db.internal port=5432 dbname=prod user=alice password={dsn_secret}"
                )

            def close(self) -> None:
                return None

        sess = Session("mock://")
        sess._is_explicit_mock = False
        sess._native_client = _LeakyPgNative()
        try:
            with pytest.raises(RuntimeError) as exc_info:
                sess.execute("RETURN 1")
            err = exc_info.value
            assert err.__context__ is None
            assert err.__cause__ is not None
            tb_text = "".join(traceback.format_exception(err))
            assert dsn_secret not in str(err)
            assert dsn_secret not in str(err.__cause__)
            assert dsn_secret not in tb_text
        finally:
            sess.close()

    def test_fallback_classifier_handles_raising_str_and_ssl_dsn_redaction(self) -> None:
        import traceback

        import psycopg
        from voyager_ogm.errors import wrap_driver_error
        from voyager_ogm.session import _classify_fallback_bridge_error

        class _RaisingStrError(Exception):
            def __str__(self) -> str:
                raise RuntimeError("boom in __str__")

        assert _classify_fallback_bridge_error(_RaisingStrError()) == "EXECUTION_ERROR"

        class SSLError(Exception):
            def __str__(self) -> str:
                raise RuntimeError("boom in __str__")

        assert _classify_fallback_bridge_error(SSLError()) == "TLS_ERROR"

        dsn_secret = "S3cr3tSslDsnPw!"
        ssl_exc = psycopg.OperationalError(
            f"SSL error: certificate verify failed host=db.internal port=5432 user=alice password={dsn_secret}"
        )
        code = _classify_fallback_bridge_error(ssl_exc)
        assert code == "TLS_ERROR"
        wrapped = wrap_driver_error(ssl_exc, code=code, engine="postgres", backend="bridge")
        assert wrapped.code == "TLS_ERROR"
        assert wrapped.cause_kind == "user"
        assert dsn_secret not in str(wrapped)
        assert dsn_secret not in str(wrapped.__cause__)
        assert dsn_secret not in "".join(traceback.format_exception(wrapped))

    def test_fallback_bridge_execution_error_redacts_dsn_without_touching_query_text(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import traceback
        from typing import Any

        import psycopg
        from voyager_ogm import Session, VoyagerError
        from voyager_ogm.bridge import DatabaseBridge
        from voyager_ogm.schema import _raise_enterprise_constraint_error
        from voyager_ogm.session import _classify_fallback_bridge_error

        dsn_secret = "S3cr3tFallbackExecPw!"
        dsn_msg = (
            "unexpected execution failure: host=db.internal port=5432 "
            f"dbname=app user=alice password={dsn_secret}"
        )
        query_msg = "query execution failed near: WHERE p.password = $x"

        assert _classify_fallback_bridge_error(psycopg.OperationalError(dsn_msg)) == (
            "EXECUTION_ERROR"
        )
        assert _classify_fallback_bridge_error(psycopg.OperationalError(query_msg)) == (
            "EXECUTION_ERROR"
        )

        class _TransientNativeClient:
            def __init__(self, *_args: Any, **_kwargs: Any) -> None:
                return None

            def execute_sync(self, *_args: Any, **_kwargs: Any) -> Any:
                raise VoyagerError("native connection reset", code="CONNECTION_FAILED")

            def close(self) -> None:
                return None

        bridge_messages = iter([dsn_msg, query_msg])

        class _FallbackPgBridge(DatabaseBridge):
            def execute(
                self, statement: str, parameters: dict[str, Any] | None = None
            ) -> list[dict[str, Any]]:
                raise psycopg.OperationalError(next(bridge_messages))

            def begin_transaction(self) -> Any:
                raise NotImplementedError

            def close(self) -> None:
                return None

        monkeypatch.setattr("voyager_ogm._voyager_rs.NativeClient", _TransientNativeClient)
        monkeypatch.setattr(
            "voyager_ogm.session.create_bridge",
            lambda _uri, is_async=False, **_kw: _FallbackPgBridge(),
        )

        sess = Session("postgresql://alice:init_pw@127.0.0.1:5432/app")
        try:
            with pytest.raises(VoyagerError) as dsn_exc_info:
                sess.execute("RETURN 1")
            dsn_err = dsn_exc_info.value
            assert dsn_err.code == "EXECUTION_ERROR"
            assert dsn_err.__context__ is None
            assert dsn_err.__cause__ is not None
            assert "password=***" in str(dsn_err)
            assert dsn_secret not in str(dsn_err)
            assert dsn_secret not in str(dsn_err.__cause__)
            assert dsn_secret not in "".join(traceback.format_exception(dsn_err))

            with pytest.raises(VoyagerError) as query_exc_info:
                sess.execute("RETURN 1")
            query_err = query_exc_info.value
            assert query_err.code == "EXECUTION_ERROR"
            assert query_err.__context__ is None
            assert query_err.__cause__ is not None
            assert "WHERE p.password = $x" in str(query_err)
            assert "WHERE p.password = $x" in str(query_err.__cause__)
        finally:
            sess.close()

        schema_secret = "S3cr3tSchemaDsnPw!"
        with pytest.raises(VoyagerError) as schema_exc_info:
            _raise_enterprise_constraint_error(
                ["CREATE CONSTRAINT c FOR (n:User) REQUIRE n.id IS UNIQUE"],
                psycopg.OperationalError(
                    "constraint error: host=db.internal port=5432 "
                    f"dbname=app user=alice password={schema_secret}"
                ),
            )
        schema_err = schema_exc_info.value
        assert schema_err.code == "SCHEMA_ERROR"
        assert schema_err.__cause__ is not None
        assert schema_secret not in str(schema_err)
        assert schema_secret not in str(schema_err.__cause__)
        assert schema_secret not in "".join(traceback.format_exception(schema_err))

    def test_query_extract_topology_and_validate_code_try_build_errors(self) -> None:
        from voyager_ogm import Node, Query, VoyagerError

        class _TopoP(Node):
            name: str

        class _TopoQ(Node):
            age: int

        bad_query = Query().match(_TopoP.alias("p")).return_(_TopoQ.alias("q").age)
        for fn in (bad_query.extract_topology, bad_query.validate):
            with pytest.raises(VoyagerError) as exc_info:
                fn()
            err = exc_info.value
            assert isinstance(err, ValueError)
            assert err.code == "INVALID_CLAUSE"
            assert err.cause_kind == "user"
