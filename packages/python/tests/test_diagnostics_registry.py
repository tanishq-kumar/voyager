"""Registry schema validation, generated tables, PyO3 call-site checks, and error attributes."""

from __future__ import annotations

import importlib.util
import sys
import warnings
from pathlib import Path

import pytest
import voyager_ogm
from voyager_ogm import (
    FieldConstraintError,
    SchemaValidationError,
    VoyagerError,
    compile_query_from_spec,
)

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
    """Verifies `scripts/check_diagnostics.py` and `scripts/generate_diagnostics.py`."""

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

    def test_fails_when_code_missing_from_registry_or_gen_include_missing(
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
pub enum ErrorCode {
    OnlyOneCode,
    MissingFromRegistry,
}
include!("error_codes_gen.rs");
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
            rust_gen_path=None,
            python_gen_path=None,
        )
        assert any("MissingFromRegistry" in err for err in errors)

        no_include = tmp_path / "error_no_inc.rs"
        no_include.write_text("pub enum ErrorCode {\n    OnlyOneCode,\n}\n", encoding="utf-8")
        errors_inc = checker.validate_registry(
            reg,
            rust_path=no_include,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
            rust_gen_path=None,
            python_gen_path=None,
        )
        assert any("error_codes_gen.rs" in err for err in errors_inc)

    def test_fails_when_python_import_missing_or_generated_files_drift(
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
        rust_gen = tmp_path / "error_codes_gen.rs"
        rust_gen.write_text("// stale rust gen\n", encoding="utf-8")
        py_gen = tmp_path / "_diagnostics_gen.py"
        py_gen.write_text("# stale python gen\n", encoding="utf-8")
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=py_err,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
            rust_gen_path=rust_gen,
            python_gen_path=py_gen,
        )
        assert any("_diagnostics_gen" in err for err in errors)
        assert any("error_codes_gen.rs" in err and "out of date" in err for err in errors)
        assert any("_diagnostics_gen.py" in err and "out of date" in err for err in errors)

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
        rust_gen = tmp_path / "error_codes_gen.rs"
        rust_gen.write_text('Self::UnsupportedDialect => "engine",\n', encoding="utf-8")
        emitters_rs = tmp_path / "mod.rs"
        emitters_rs.write_text(
            'pub const SUPPORTED_QUERY_DIALECTS: &[&str] = &["cypher", "falkordb", "duck_pgq"];\n',
            encoding="utf-8",
        )
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=emitters_rs,
            pyo3_path=None,
            rust_gen_path=rust_gen,
            python_gen_path=None,
        )
        assert any("invalid engines" in err for err in errors)
        assert any("error_codes_gen.rs" in err and "out of date" in err for err in errors)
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

    def test_fails_when_warning_cause_kind_drifts_in_generated_tables(self, tmp_path: Path) -> None:
        checker = _load_checker()
        gen = checker._load_generator()
        rust_gen = tmp_path / "error_codes_gen.rs"
        py_gen = tmp_path / "_diagnostics_gen.py"
        gen.generate_all(checker.DEFAULT_REGISTRY, rust_gen, py_gen, check_only=False)
        assert (
            checker.validate_registry(
                rust_gen_path=rust_gen,
                python_gen_path=py_gen,
                python_pkg_dir=None,
                crates_dir=None,
                pyo3_path=None,
            )
            == []
        )

        reg_text = (REPO_ROOT / "spec" / "diagnostics" / "registry.toml").read_text("utf-8")
        mut_reg = reg_text.replace(
            'code = "DUCKDB_UNION_POLARS_FALLBACK"\nseverity = "warning"\narea = "value"\ncause_kind = "engine"',
            'code = "DUCKDB_UNION_POLARS_FALLBACK"\nseverity = "warning"\narea = "value"\ncause_kind = "user"',
            1,
        )
        assert mut_reg != reg_text
        reg = tmp_path / "registry.toml"
        reg.write_text(mut_reg, encoding="utf-8")
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
            rust_gen_path=rust_gen,
            python_gen_path=py_gen,
        )
        assert any("error_codes_gen.rs" in err and "out of date" in err for err in errors)

    def test_fails_on_adhoc_pyo3_error_construction_outside_errors_rs(self, tmp_path: Path) -> None:
        checker = _load_checker()
        pyo3_dir = tmp_path / "src"
        pyo3_dir.mkdir()
        (pyo3_dir / "errors.rs").write_text(
            'fn ok() { let _ = VoyagerError::new_err("allowed inside errors.rs"); }\n',
            encoding="utf-8",
        )
        (pyo3_dir / "lib.rs").write_text(
            """
fn bad_one() { let _ = VoyagerError::new_err("nope"); }
fn bad_two(e: voyager_ogm::Error) { let _ = PyValueError::new_err(e.to_string()); }
fn bad_three(e: voyager_ogm::Error) { let _ = make_voyager_err(e.code(), e.to_string()); }
fn bad_four() { let _ = PyNotImplementedError::new_err("nope"); }
#[cfg(test)]
mod tests {
    fn ok_in_test() { let _ = VoyagerError::new_err("test"); }
}
""",
            encoding="utf-8",
        )
        violations = checker.extract_pyo3_adhoc_error_sites(pyo3_dir)
        assert any("VoyagerError::new_err" in v for v in violations)
        assert any("PyValueError/PyRuntimeError" in v for v in violations)
        assert any("make_voyager_err" in v for v in violations)
        assert any("PyNotImplementedError::new_err" in v for v in violations)
        assert not any(v.startswith("errors.rs:") for v in violations)
        assert len(violations) == 4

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

    def test_fails_when_generated_tables_drift_from_registry(self, tmp_path: Path) -> None:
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
""",
            encoding="utf-8",
        )
        rust_gen = tmp_path / "error_codes_gen.rs"
        py_gen = tmp_path / "_diagnostics_gen.py"
        gen = checker._load_generator()
        gen.generate_all(reg, rust_gen, py_gen, check_only=False)
        assert (
            checker.validate_registry(
                reg,
                rust_path=None,
                python_path=None,
                schema_path=None,
                python_pkg_dir=None,
                emitters_path=None,
                pyo3_path=None,
                rust_gen_path=rust_gen,
                python_gen_path=py_gen,
            )
            == []
        )

        rust_gen.write_text(rust_gen.read_text("utf-8") + "// drifted\n", encoding="utf-8")
        errors = checker.validate_registry(
            reg,
            rust_path=None,
            python_path=None,
            schema_path=None,
            python_pkg_dir=None,
            emitters_path=None,
            pyo3_path=None,
            rust_gen_path=rust_gen,
            python_gen_path=py_gen,
        )
        assert any("error_codes_gen.rs" in err for err in errors)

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

    def test_fails_when_lint_code_missing_or_severity_drifts(self, tmp_path: Path) -> None:
        checker = _load_checker()
        reg = tmp_path / "registry.toml"
        reg.write_text(
            """
[meta]
version = 1
retired = []

[[diagnostic]]
code = "DRIFTED_LINT"
severity = "error"
area = "schema"
cause_kind = "user"
raised_as = "report"
rust = false
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["all"]
example = "# pass"
""",
            encoding="utf-8",
        )
        lint_rs = tmp_path / "loader.rs"
        lint_rs.write_text(
            """
fn lint() {
    issues.push(LintIssue {
        severity: LintSeverity::Warning,
        revision_id: None,
        code: "DRIFTED_LINT".to_string(),
        message: "msg".to_string(),
    });
    issues.push(LintIssue {
        severity: LintSeverity::Warning,
        revision_id: None,
        code: "UNREGISTERED_LINT".to_string(),
        message: "msg".to_string(),
    });
}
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
            lint_path=lint_rs,
        )
        assert any("UNREGISTERED_LINT" in err for err in errors)
        assert any("DRIFTED_LINT" in err and "severity" in err for err in errors)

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
            "READ_ONLY_VIOLATION": "READ_ONLY_VIOLATION",
            "READ_ONLY_UNSUPPORTED": "READ_ONLY_UNSUPPORTED",
            "DESTRUCTIVE_OPERATION_BLOCKED": "DESTRUCTIVE_OPERATION_BLOCKED",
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

        compiled_query_examples = 0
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
                        for statement in tree.body:
                            if isinstance(statement, ast.Expr) and "Query" in ast.unparse(
                                statement.value
                            ):
                                built = eval(
                                    compile(
                                        ast.Expression(statement.value),
                                        f"registry.toml:{code}",
                                        "eval",
                                    ),
                                    ns,
                                )
                                if isinstance(built, Query):
                                    compiled_query_examples += 1
                                    for dialect in ("sql_pgq", "duck_pgq"):
                                        result = built.compile(
                                            dialect=dialect, graph_name="diagnostics_example"
                                        )
                                        assert result.statement, (code, dialect)
            finally:
                sess.close()
                new_sess = ns.get("session")
                if isinstance(new_sess, Session) and new_sess is not sess:
                    new_sess.close()
        assert compiled_query_examples > 0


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
