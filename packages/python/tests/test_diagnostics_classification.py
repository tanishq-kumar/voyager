"""Unit tests for error classification, native code extraction, and session/bridge wrapping."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path

import pytest
import voyager_ogm
from voyager_ogm import (
    FieldConstraintError,
    SchemaValidationError,
    VoyagerError,
    compile_query_from_spec,
)
from voyager_ogm.errors import (
    CONFORMANCE_CODES,
    DIAGNOSTIC_CODES,
)

REPO_ROOT = Path(__file__).resolve().parents[3]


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

    def test_multistatement_params_inside_transaction_and_async_transaction(self) -> None:
        import asyncio

        from voyager_ogm import AsyncSession, Session

        stmt = "CREATE TABLE t447_tx AS SELECT $v AS x; SELECT * FROM t447_tx"
        with Session("duckdb://:memory:") as session:
            with pytest.raises(VoyagerError) as sync_exc, session.transaction() as tx:
                tx.execute(stmt, parameters={"v": 1})
            assert sync_exc.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"
            assert sync_exc.value.context.get("engine") == "duckdb"

        async def _check() -> None:
            async with AsyncSession("duckdb://:memory:") as session:
                with pytest.raises(VoyagerError) as async_exc:
                    async with session.transaction() as tx:
                        await tx.execute(stmt, parameters={"v": 1})
                assert async_exc.value.code == "DUCKDB_MULTISTATEMENT_PARAMS"
                assert async_exc.value.context.get("engine") == "duckdb"

        asyncio.run(_check())


class TestDriverErrorContextWrapping:
    """Verifies exception classification, native_code extraction, and boundary wrapping."""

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

    @pytest.mark.parametrize(
        "point_kwargs",
        [
            {},
            {"x": 1.0},
            {"latitude": 10.0},
            {"longitude": 10.0},
        ],
    )
    def test_point_missing_coordinates_raises_coded_voyager_error(
        self, point_kwargs: dict[str, float]
    ) -> None:
        from voyager_ogm import Point

        with pytest.raises(VoyagerError) as exc_info:
            Point(**point_kwargs)
        err = exc_info.value
        assert isinstance(err, ValueError)
        assert err.code == "MISSING_COORDINATES"
        assert err.cause_kind == "user"

    @pytest.mark.parametrize(
        ("err_factory", "expected_cause_kind"),
        [
            (lambda: VoyagerError("plain"), None),
            (lambda: VoyagerError("unknown", code="NO_SUCH_CODE"), None),
            (lambda: VoyagerError("spec", code="INVALID_SPEC"), "user"),
            (lambda: VoyagerError("path", code="INVALID_PATH"), "user"),
            (lambda: VoyagerError("conn", code="CONNECTION_FAILED"), "transient"),
            (lambda: VoyagerError("tls", code="TLS_ERROR"), "user"),
            (lambda: VoyagerError("internal", code="INTERNAL_ERROR"), "voyager"),
            (lambda: SchemaValidationError("bad"), "user"),
            (lambda: FieldConstraintError("Person", "age", "ge", -1), "user"),
            (lambda: VoyagerError("duck", code="DUCKDB_MULTISTATEMENT_PARAMS"), "engine"),
        ],
    )
    def test_voyager_error_cause_kind_getter(
        self, err_factory: Callable[[], VoyagerError], expected_cause_kind: str | None
    ) -> None:
        assert err_factory().cause_kind == expected_cause_kind

    def test_unsupported_dialect_lists_all_dialects_and_preserves_duck_pgq(self) -> None:
        from voyager_ogm import Query

        with pytest.raises(VoyagerError) as exc_info:
            Query().compile("mongodb")
        msg = str(exc_info.value)
        for name in ("cypher", "cypher_25", "falkordb", "age", "iso_gql", "sql_pgq", "duck_pgq"):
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
                lambda: __import__("neo4j.exceptions", fromlist=["ClientError"]).ClientError(
                    "Neo.ClientError.Schema.ConstraintValidationFailed: Node(1) already exists with label `Person` and property `email` = 'ada@example.com'"
                ),
                "UNIQUE_VIOLATION",
            ),
            (
                lambda: __import__("psycopg.errors", fromlist=["UndefinedTable"]).UndefinedTable(
                    'relation "person" does not exist'
                ),
                "UNKNOWN_NODE_LABEL",
            ),
            (
                lambda: __import__("psycopg.errors", fromlist=["UndefinedColumn"]).UndefinedColumn(
                    'column "email" does not exist'
                ),
                "UNKNOWN_PROPERTY",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["UndefinedFunction"]
                ).UndefinedFunction("function to_upper(integer) does not exist"),
                "UNKNOWN_FUNCTION",
            ),
            (
                lambda: __import__("psycopg.errors", fromlist=["UniqueViolation"]).UniqueViolation(
                    'duplicate key value violates unique constraint "uq_email"'
                ),
                "UNIQUE_VIOLATION",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["NotNullViolation"]
                ).NotNullViolation('null value in column "name" violates not-null constraint'),
                "NOT_NULL_VIOLATION",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["ForeignKeyViolation"]
                ).ForeignKeyViolation("insert or update violates foreign key constraint"),
                "INCOMPATIBLE_ENDPOINTS",
            ),
            (
                lambda: __import__(
                    "psycopg.errors", fromlist=["InvalidTextRepresentation"]
                ).InvalidTextRepresentation(
                    'invalid input syntax for type integer: "nope" (SQLSTATE 22P02)'
                ),
                "PROPERTY_TYPE_MISMATCH",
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
                "UNKNOWN_DATABASE",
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
            "neo4j-constraint-validation-unique",
            "pg-undefined-table",
            "pg-undefined-column",
            "pg-undefined-function",
            "pg-unique-violation",
            "pg-not-null-violation",
            "pg-foreign-key-violation",
            "pg-invalid-text-representation",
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
        for canonical in (
            "cypher",
            "cypher_25",
            "falkordb",
            "age",
            "iso_gql",
            "sql_pgq",
            "duck_pgq",
        ):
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
            == "UNIQUE_VIOLATION"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: column "email" does not exist (SQLSTATE 42703)'
            )
            == "UNKNOWN_PROPERTY"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: database "nope" does not exist (SQLSTATE 3D000)'
            )
            == "UNKNOWN_DATABASE"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                "ERROR: function missing(integer) does not exist (SQLSTATE 42883)"
            )
            == "UNKNOWN_FUNCTION"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: duplicate key value violates unique constraint "uq_email" (SQLSTATE 23505)'
            )
            == "UNIQUE_VIOLATION"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: null value in column "name" violates not-null constraint (SQLSTATE 23502)'
            )
            == "NOT_NULL_VIOLATION"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: schema "missing" does not exist (SQLSTATE 3F000)'
            )
            == "UNKNOWN_GRAPH"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: constraint "missing" does not exist (SQLSTATE 42704)'
            )
            == "SCHEMA_ERROR"
        )
        assert (
            NativeCircuitRouter.semantic_error_code('ERROR: widget "missing" does not exist')
            == "SCHEMA_ERROR"
        )
        assert (
            NativeCircuitRouter.semantic_error_code(
                'ERROR: invalid input syntax for type integer: "SQLSTATE 23505: x" (SQLSTATE 22P02)'
            )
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

    def test_is_query_semantic_error_consults_native_codes_for_opaque_messages(self) -> None:
        import psycopg.errors
        from voyager_ogm.errors import VoyagerError
        from voyager_ogm.session import _is_query_semantic_error

        # psycopg 3 exposes SQLSTATE as a class attribute; the message is opaque.
        assert _is_query_semantic_error(psycopg.errors.UndefinedTable("opaque"))
        assert _is_query_semantic_error(psycopg.errors.UndefinedColumn("opaque"))
        assert _is_query_semantic_error(psycopg.errors.InvalidTextRepresentation("opaque"))
        # Connection-class SQLSTATEs stay transient.
        assert not _is_query_semantic_error(psycopg.errors.ConnectionFailure("opaque"))

        class FakePsycopg2Error(Exception):
            pgcode = "42703"

        assert _is_query_semantic_error(FakePsycopg2Error("opaque"))

        class _Diag:
            sqlstate = "42P01"

        class FakeDiagError(Exception):
            diag = _Diag()

        assert _is_query_semantic_error(FakeDiagError("opaque"))

        class FakeNeoError(Exception):
            code = "Neo.ClientError.Statement.SyntaxError"

        assert _is_query_semantic_error(FakeNeoError("opaque"))

        protocol_error = VoyagerError("opaque", code="PROTOCOL_ERROR")
        protocol_error.context = {"native_code": "42P01"}
        assert _is_query_semantic_error(protocol_error)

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

    @pytest.mark.parametrize("method_name", ["extract_topology", "validate"])
    def test_query_extract_topology_and_validate_code_try_build_errors(
        self, method_name: str
    ) -> None:
        from voyager_ogm import Node, Query, VoyagerError

        class _TopoP(Node):
            name: str

        class _TopoQ(Node):
            age: int

        bad_query = Query().match(_TopoP.alias("p")).return_(_TopoQ.alias("q").age)
        with pytest.raises(VoyagerError) as exc_info:
            getattr(bad_query, method_name)()
        err = exc_info.value
        assert isinstance(err, ValueError)
        assert err.code == "INVALID_CLAUSE"
        assert err.cause_kind == "user"
