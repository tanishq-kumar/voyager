"""Native server codes decide whether generic execution errors are transient."""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm import Session, VoyagerError
from voyager_ogm.session import _is_query_semantic_error


@pytest.mark.parametrize(
    "native_code",
    ["53300", "57P01", "08006"],
)
def test_execution_error_with_transport_native_code_is_transient(native_code: str) -> None:
    err = VoyagerError(
        "server reported a native failure",
        code="EXECUTION_ERROR",
        context={"native_code": native_code},
    )
    assert not _is_query_semantic_error(err)


@pytest.mark.parametrize(
    "native_code",
    ["42601", "23505", "Neo.ClientError.Statement.SyntaxError"],
)
def test_execution_error_with_query_native_code_is_semantic(native_code: str) -> None:
    err = VoyagerError(
        "server reported a native failure",
        code="EXECUTION_ERROR",
        context={"native_code": native_code},
    )
    assert _is_query_semantic_error(err)


def test_execution_error_without_native_code_keeps_semantic_default() -> None:
    assert _is_query_semantic_error(VoyagerError("opaque", code="EXECUTION_ERROR"))


@pytest.mark.parametrize(
    ("native_code", "expected"),
    [("53300", False), ("57P01", False), ("42601", True)],
)
def test_protocol_error_also_consults_native_code(native_code: str, expected: bool) -> None:
    err = VoyagerError("opaque", code="PROTOCOL_ERROR", context={"native_code": native_code})
    assert _is_query_semantic_error(err) is expected


@pytest.mark.parametrize(
    ("native_code", "expected"),
    [("53300", False), ("08006", False), ("23505", True)],
)
def test_execution_error_consults_sqlstate_attribute(native_code: str, expected: bool) -> None:
    err = VoyagerError("opaque", code="EXECUTION_ERROR")
    err.sqlstate = native_code
    assert _is_query_semantic_error(err) is expected


@pytest.mark.parametrize(
    ("native_code", "expected"),
    [("53300", False), ("08006", False), ("42601", True)],
)
def test_execution_error_consults_sqlstate_message_suffix(native_code: str, expected: bool) -> None:
    err = VoyagerError(f"opaque (SQLSTATE {native_code})", code="EXECUTION_ERROR")
    assert _is_query_semantic_error(err) is expected


class _FailingNativeClient:
    def __init__(self, error: Exception) -> None:
        self.error = error

    def execute_sync(self, query: str, params: dict[str, Any] | None = None) -> Any:
        raise self.error

    def ping_sync(self) -> bool:
        return True

    def close(self) -> None:
        pass


def test_repeated_transient_native_code_trips_circuit() -> None:
    error = VoyagerError(
        "too many clients already",
        code="EXECUTION_ERROR",
        context={"native_code": "53300"},
    )
    session = Session(
        bridge=_FailingNativeClient(error),
        backend="auto",
        circuit_failure_threshold=2,
        circuit_cooldown_seconds=60,
    )
    session._is_explicit_mock = True
    try:
        for _ in range(2):
            session.execute("SELECT 1 AS n")
        assert session.circuit_router.consecutive_failures == 2
        assert session.circuit_router.state == "open"
        assert session.backend == "bridge"
    finally:
        session.close()


def test_repeated_semantic_native_code_does_not_trip_circuit() -> None:
    error = VoyagerError(
        "syntax error at or near SELECT",
        code="EXECUTION_ERROR",
        context={"native_code": "42601"},
    )
    session = Session(
        bridge=_FailingNativeClient(error),
        backend="auto",
        circuit_failure_threshold=2,
        circuit_cooldown_seconds=60,
    )
    session._is_explicit_mock = True
    try:
        for _ in range(3):
            with pytest.raises(VoyagerError):
                session.execute("SELECT 1 AS n")
        assert session.circuit_router.consecutive_failures == 0
        assert session.circuit_router.state == "closed"
        assert session.backend == "native"
    finally:
        session.close()
