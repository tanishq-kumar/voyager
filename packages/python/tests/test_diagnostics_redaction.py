"""Unit tests for credential redaction across URIs, libpq DSNs, exception chains, and logs."""

from __future__ import annotations

import pytest
from voyager_ogm import VoyagerError


class TestCredentialRedaction:
    """Verifies secret scrubbing across URIs, DSNs, exception chains, and native fallback logs."""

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

    @pytest.mark.parametrize(
        ("action", "is_async"),
        [
            ("execute", False),
            ("execute_to_arrow", False),
            ("transaction", False),
            ("ping", False),
            ("execute", True),
            ("execute_to_arrow", True),
            ("transaction", True),
            ("ping", True),
        ],
    )
    def test_native_client_methods_raise_coded_voyager_error_without_secrets(
        self,
        monkeypatch: pytest.MonkeyPatch,
        action: str,
        is_async: bool,
    ) -> None:
        import asyncio

        from voyager_ogm import AsyncSession, NativeClient, Session

        # Real invalid URI path exercises Rust NetError -> VoyagerError without network sockets.
        with pytest.raises(VoyagerError) as invalid_exc:
            NativeClient("not-a-valid-uri://u:secret@127.0.0.1:7687")
        assert invalid_exc.value.code == "INVALID_URI"
        assert "secret" not in str(invalid_exc.value)

        injected = VoyagerError(
            "[CONNECTION_FAILED] Connection refused for bolt://u:***@127.0.0.1:7687",
            code="CONNECTION_FAILED",
            context={"backend": "native"},
        )

        class _FailingNativeClient:
            def execute_sync(self, *_a: object, **_kw: object) -> object:
                raise injected

            def execute_arrow_sync(self, *_a: object, **_kw: object) -> object:
                raise injected

            def ping_sync(self, *_a: object, **_kw: object) -> object:
                raise injected

            def begin_transaction_sync(self, *_a: object, **_kw: object) -> object:
                raise injected

            async def execute(self, *_a: object, **_kw: object) -> object:
                raise injected

            async def execute_arrow(self, *_a: object, **_kw: object) -> object:
                raise injected

            async def ping(self, *_a: object, **_kw: object) -> object:
                raise injected

            async def begin_transaction(self, *_a: object, **_kw: object) -> object:
                raise injected

            def close(self) -> None:
                return None

            async def close_async(self) -> None:
                return None

        monkeypatch.setattr(
            "voyager_ogm._voyager_rs.NativeClient",
            lambda *_a, **_kw: _FailingNativeClient(),
        )

        if not is_async:
            session = Session("bolt://u:secret@127.0.0.1:7687", backend="native")
            try:
                with pytest.raises(VoyagerError) as exc_info:
                    if action == "execute":
                        session.execute("RETURN 1")
                    elif action == "execute_to_arrow":
                        session.execute_to_arrow("RETURN 1")
                    elif action == "transaction":
                        with session.transaction():
                            pass
                    else:
                        assert session._native_client is not None
                        session._native_client.ping_sync()
                err = exc_info.value
                assert isinstance(err, ValueError)
                assert err.code == "CONNECTION_FAILED"
                assert err.context.get("backend") == "native"
                assert "secret" not in str(err)
                assert "secret" not in str(err.context)
            finally:
                session.close()
        else:

            async def _check() -> None:
                async_session = AsyncSession("bolt://u:secret@127.0.0.1:7687", backend="native")
                try:
                    with pytest.raises(VoyagerError) as exc_info:
                        if action == "execute":
                            await async_session.execute("RETURN 1")
                        elif action == "execute_to_arrow":
                            await async_session.execute_to_arrow("RETURN 1")
                        elif action == "transaction":
                            async with async_session.transaction():
                                pass
                        else:
                            assert async_session._native_client is not None
                            await async_session._native_client.ping()
                    err = exc_info.value
                    assert isinstance(err, ValueError)
                    assert err.code == "CONNECTION_FAILED"
                    assert err.context.get("backend") == "native"
                    assert "secret" not in str(err)
                    assert "secret" not in str(err.context)
                finally:
                    await async_session.close()

            asyncio.run(_check())

    @pytest.mark.parametrize(
        ("raw_text", "expected"),
        [
            ("ratio a://b:c@d", "ratio a://b:c@d"),
            ("not_bolt://u:secret@h", "not_bolt://u:secret@h"),
            ("not_bolt://h?password=secret", "not_bolt://h?password=secret"),
            ("fail bolt://u:secret@host:7687/db", "fail bolt://u:***@host:7687/db"),
            (
                "fail postgresql+ssc://u:secret@host:5432/db",
                "fail postgresql+ssc://u:***@host:5432/db",
            ),
            ("fail valkeys://u:secret@host:6379", "fail valkeys://u:***@host:6379"),
            (
                "fail postgresql://alice@db:5432/app?password=secret&sslmode=require",
                "fail postgresql://alice@db:5432/app?password=***&sslmode=require",
            ),
            (
                "fail falkordb://127.0.0.1:6379?token=tok123&db=0",
                "fail falkordb://127.0.0.1:6379?token=***&db=0",
            ),
        ],
    )
    def test_uri_redaction_ignores_non_uri_schemes(self, raw_text: str, expected: str) -> None:
        from voyager_ogm.errors import _redact_uri_credentials

        assert _redact_uri_credentials(raw_text) == expected

    @pytest.mark.parametrize(
        ("raw_text", "expected"),
        [
            ("bolt://u:1234 abc@host:7687 refused", "bolt://u:***@host:7687 refused"),
            ("bolt://u:12 34@host", "bolt://u:***@host"),
            (
                "bolt://host:7687 refused by admin@example.com",
                "bolt://host:***@example.com",
            ),
        ],
    )
    def test_uri_redaction_masks_numeric_spaced_passwords(
        self, raw_text: str, expected: str
    ) -> None:
        from voyager_ogm.errors import _redact_uri_credentials

        assert _redact_uri_credentials(raw_text) == expected

    @pytest.mark.parametrize(
        ("raw_text", "expected"),
        [
            ("connect failed for bolt://u:my pass", "connect failed for bolt://u:***"),
            ("failed bolt://u:my pass after 3 retries", "failed bolt://u:***"),
            (
                "bolt://u:my pass postgresql://u2:p@h2",
                "bolt://u:*** postgresql://u2:***@h2",
            ),
            ("bolt://host:7687 after 3 retries", "bolt://host:7687 after 3 retries"),
            ("a€://x", "a€://x"),
            ("a𝄞://x", "a𝄞://x"),
            ("éé://host", "éé://host"),
            ("bolt://üser:päss@hôst", "bolt://üser:***@hôst"),
        ],
    )
    def test_uri_redaction_masks_truncated_and_multibyte_uris(
        self, raw_text: str, expected: str
    ) -> None:
        from voyager_ogm.errors import _redact_uri_credentials

        assert _redact_uri_credentials(raw_text) == expected

    def test_uri_redaction_masks_passwords_beyond_the_lookahead(self) -> None:
        from voyager_ogm.errors import _redact_uri_credentials

        long_password = f"bolt://u:my {'x' * 2000} @h"
        assert _redact_uri_credentials(long_password) == "bolt://u:***"
        inside_lookahead = f"bolt://u:my {'x' * 1000}@h"
        assert _redact_uri_credentials(inside_lookahead) == "bolt://u:***@h"

    def test_uri_redaction_never_panics_on_utf8_prefixes(self) -> None:
        from voyager_ogm.errors import _redact_uri_credentials

        text = "démo€𝄞://üser:my päss@hôst:7ß77 postgresql://écrit:mot de passe@hôte/db"
        for index in range(len(text)):
            _redact_uri_credentials(text[:index])
        _redact_uri_credentials(text)

    def test_uri_redaction_query_params_and_mask_uri_password(self) -> None:
        from voyager_ogm.bridges.base import mask_uri_password
        from voyager_ogm.errors import wrap_driver_error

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
