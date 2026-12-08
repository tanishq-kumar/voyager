"""Input and validation errors must not degrade a ``backend="auto"`` session."""

from __future__ import annotations

from typing import Any
from unittest import mock

import pytest
from voyager_ogm import Session, VoyagerError


class _FailingNativeClient:
    def __init__(self, error: Exception) -> None:
        self.error = error
        self.calls = 0

    def execute_sync(self, query: str, params: dict[str, Any] | None = None) -> Any:
        self.calls += 1
        raise self.error

    def ping_sync(self) -> bool:
        return True

    def close(self) -> None:
        pass


@pytest.mark.parametrize(
    ("code", "message"),
    [
        (
            "INVALID_INPUT",
            'Invalid parameter name "1": parameter names must start with a letter or underscore',
        ),
        (
            "UNTERMINATED_QUERY_TEXT",
            "Unterminated query text: unterminated string literal in query text at byte offset 7",
        ),
    ],
)
def test_input_errors_raise_once_without_fallback(code: str, message: str) -> None:
    native = _FailingNativeClient(VoyagerError(message, code=code))
    session = Session(bridge=native, backend="auto", circuit_failure_threshold=1)
    sentinel_bridge = mock.MagicMock()
    session._bridge = sentinel_bridge

    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute("SELECT 1 AS v", {"1": 1})

        assert exc_info.value.code == code
        assert native.calls == 1
        assert sentinel_bridge.method_calls == []
        assert session.circuit_router.state == "closed"
        assert session.circuit_router.consecutive_failures == 0
        assert session.backend == "native"
    finally:
        session.close()
