"""Unit tests for the diagnostics registry, checker script, and structured error/warning types."""

from __future__ import annotations

import importlib.util
import sys
import warnings
from pathlib import Path

import pytest
import voyager_ogm
from voyager_ogm import (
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
summary = "Summary present."
why = "Why present."
fix = ""
engines = ["all"]
example = "pass"
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(reg, rust_path=None, python_path=None)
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
        errors = checker.validate_registry(reg, rust_path=rust_rs, python_path=None)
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
        errors = checker.validate_registry(reg, rust_path=None, python_path=py_err)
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
summary = "Summary."
why = "Why."
fix = "Fix."
engines = ["duckdb"]
example = "pass"
""",
            encoding="utf-8",
        )
        errors = checker.validate_registry(reg, rust_path=None, python_path=None)
        assert any("numeric ID" in err for err in errors)
        assert any("retired code name" in err for err in errors)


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
        assert DIAGNOSTIC_CODES == ERROR_CODES | WARNING_CODES
        assert "DUCKDB_UNION_POLARS_FALLBACK" in WARNING_CODES
        assert "INVALID_SPEC" in ERROR_CODES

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
