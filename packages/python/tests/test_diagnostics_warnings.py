"""Unit tests for Voyager warning hierarchy, formatting, silencing, and async deferrals."""

from __future__ import annotations

import warnings
from pathlib import Path

import pytest
from voyager_ogm import (
    VoyagerWarning,
    silence_warning,
)
from voyager_ogm.errors import (
    CONFORMANCE_CODES,
    DIAGNOSTIC_CODES,
    ERROR_CODES,
    MIGRATION_LINT_CODES,
    WARNING_CODES,
    VoyagerDriverWarning,
    VoyagerMigrationWarning,
    VoyagerQueryWarning,
    VoyagerSchemaWarning,
    VoyagerTxWarning,
    VoyagerValueWarning,
    emit_warning,
    format_diagnostic,
)

REPO_ROOT = Path(__file__).resolve().parents[3]


class TestVoyagerWarningsAndSilencing:
    """Verifies VoyagerWarning hierarchy, message anatomy, and targeted silence_warning."""

    def test_warning_hierarchy_and_exports(self) -> None:
        for cls in (
            VoyagerValueWarning,
            VoyagerSchemaWarning,
            VoyagerQueryWarning,
            VoyagerDriverWarning,
            VoyagerMigrationWarning,
            VoyagerTxWarning,
        ):
            assert issubclass(cls, VoyagerWarning)
            assert issubclass(cls, UserWarning)
        assert DIAGNOSTIC_CODES == (
            ERROR_CODES | WARNING_CODES | CONFORMANCE_CODES | MIGRATION_LINT_CODES
        )
        assert "DUCKDB_UNION_POLARS_FALLBACK" in WARNING_CODES
        assert "PROFILE_GUARDRAIL_NOT_ENFORCED" not in WARNING_CODES
        assert "MIGRATION_STEP_WARNING" in WARNING_CODES
        assert "UNDECLARED_PROPERTY" in CONFORMANCE_CODES
        assert "UNDIRECTED_TRAVERSAL" in CONFORMANCE_CODES
        assert "MISSING_DOWNGRADE" in MIGRATION_LINT_CODES
        assert "MISSING_DOWNGRADE" not in CONFORMANCE_CODES
        assert "UNDECLARED_PROPERTY" not in WARNING_CODES
        assert "UNDIRECTED_TRAVERSAL" not in WARNING_CODES
        assert "INVALID_SPEC" in ERROR_CODES
        assert "INVALID_SCHEMA" in ERROR_CODES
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

    def test_silence_warning_rejects_migration_lint_report_codes(self) -> None:
        for report_code in ("MISSING_DOWNGRADE", "UNSUPPORTED_BY_ENGINE"):
            with pytest.raises(ValueError, match="migration lint report code"):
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


class TestAsyncWarningDeferrals:
    """Verifies warning flushing across concurrent asyncio tasks and polars bridges."""

    def test_async_deferred_warnings_gather_create_task_error_and_cancel(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import asyncio
        from typing import Any

        import duckdb
        from voyager_ogm import AsyncSession
        from voyager_ogm.bridge import AsyncDuckDbBridge
        from voyager_ogm.errors import VoyagerValueWarning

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
