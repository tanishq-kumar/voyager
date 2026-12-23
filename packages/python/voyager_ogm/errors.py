"""Structured errors, warnings, and diagnostic codes for Voyager OGM.

All symbolic diagnostic codes declared here are verified in CI against
`spec/diagnostics/registry.toml` by `just diagnostics-check`.
"""

from __future__ import annotations

import asyncio
import contextvars
import difflib
import inspect
import re
import sys
import warnings
from collections.abc import Callable, Generator
from contextlib import contextmanager
from typing import Any, TypeVar

from voyager_ogm._diagnostics_gen import (
    CONFORMANCE_CODES,
    DIAGNOSTIC_CODES,
    ERROR_CODES,
    MIGRATION_LINT_CODES,
    WARNING_CODES,
)
from voyager_ogm._voyager_rs import (
    VoyagerError,
    VoyagerTransactionError,
)
from voyager_ogm._voyager_rs import (
    redact_connection_credentials as _redact_connection_credentials,
)
from voyager_ogm._voyager_rs import (
    redact_uri_credentials as _redact_uri_credentials,
)


class VoyagerRuntimeError(VoyagerError, RuntimeError):
    """Voyager OGM runtime error carrying a structured error code."""


class ReadOnlyViolationError(VoyagerRuntimeError):
    """Raised when a mutating operation is rejected in read-only mode."""

    def __init__(
        self,
        message: str = "",
        *args: Any,
        code: str = "READ_ONLY_VIOLATION",
        context: dict[str, Any] | None = None,
        docs_url: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            message,
            *args,
            code=code,
            context=context,
            docs_url=docs_url,
            **kwargs,
        )


# Public name used by the issue's API and by the native error bridge.
ReadOnlyViolation = ReadOnlyViolationError


class VoyagerInputValueError(VoyagerError, ValueError):
    """Voyager OGM input validation error carrying a structured error code."""

    def __init__(
        self,
        message: str = "",
        *args: Any,
        code: str = "INVALID_INPUT",
        context: dict[str, Any] | None = None,
        docs_url: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            message,
            *args,
            code=code,
            context=context,
            docs_url=docs_url,
            **kwargs,
        )


class SchemaValidationError(VoyagerError):
    """Raised when a graph entity or query topology fails schema validation."""

    def __init__(
        self,
        message: str = "",
        *args: Any,
        code: str = "SCHEMA_VALIDATION_ERROR",
        context: dict[str, Any] | None = None,
        docs_url: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            message,
            *args,
            code=code,
            context=context,
            docs_url=docs_url,
            **kwargs,
        )


class AmbiguousModelError(SchemaValidationError):
    """Raised when several models match an element's labels equally well."""

    def __init__(
        self,
        message: str = "",
        *args: Any,
        code: str = "AMBIGUOUS_MODEL",
        context: dict[str, Any] | None = None,
        docs_url: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(
            message,
            *args,
            code=code,
            context=context,
            docs_url=docs_url,
            **kwargs,
        )


class FieldConstraintError(SchemaValidationError, ValueError):
    """Raised when a field value violates declared field constraints.

    Attributes:
        model: Model class or model name.
        model_name: String name of the model.
        field: Property name.
        constraint: Name of the constraint violated ('pattern', 'ge', 'gt', 'le', 'lt', 'min_length', 'max_length', 'choices').
        value: The offending value.
    """

    def __init__(
        self,
        model: type | str | None,
        field: str,
        constraint: str,
        value: Any,
        message: str | None = None,
    ) -> None:
        self.model = model
        self.model_name = getattr(model, "__name__", str(model)) if model is not None else ""
        self.field = field
        self.constraint = constraint
        self.value = value
        if message is None:
            prefix = f"{self.model_name}.{field}" if self.model_name else field
            message = f"{prefix}: value {value!r} violates {constraint} constraint"
        super().__init__(
            message,
            code="FIELD_CONSTRAINT_ERROR",
            context={
                "model": self.model_name,
                "field": field,
                "constraint": constraint,
            },
        )


_ERROR_CLASS_BY_CODE: dict[str, type[VoyagerError]] = {
    "TRANSACTION_ERROR": VoyagerTransactionError,
    "READ_ONLY_VIOLATION": ReadOnlyViolation,
    "INVALID_SCHEMA": SchemaValidationError,
    "SCHEMA_VALIDATION_ERROR": SchemaValidationError,
    "AMBIGUOUS_MODEL": AmbiguousModelError,
    "INVALID_INPUT": VoyagerInputValueError,
}


def _error_class_for_code(code: str) -> type[VoyagerError]:
    """Returns the Python exception subclass raised for a diagnostic code.

    Shared by ``wrap_driver_error`` (bridge path) and the Rust PyO3 error
    boundary (native path) so both backends raise the same subclass for every
    code.
    """
    return _ERROR_CLASS_BY_CODE.get(code, VoyagerError)


class VoyagerWarning(UserWarning):
    """Base class for all coded Voyager OGM warnings."""


class VoyagerValueWarning(VoyagerWarning):
    """Warning emitted for lossy or fallback value/Arrow/Polars conversions."""


class VoyagerSchemaWarning(VoyagerWarning):
    """Warning emitted for schema reflection, annotation, or DDL fallbacks."""


class VoyagerMigrationWarning(VoyagerWarning):
    """Warning emitted for migration step caveats or skipped unsupported DDL."""


class VoyagerQueryWarning(VoyagerWarning):
    """Warning emitted for query compilation, parameter binding, or AST caveats."""


class VoyagerDriverWarning(VoyagerWarning):
    """Warning emitted for driver, bridge, or transport fallbacks."""


class VoyagerTxWarning(VoyagerWarning):
    """Warning emitted for transaction or unit-of-work lifecycle caveats."""


WARNING_CLASSES_BY_AREA: dict[str, type[VoyagerWarning]] = {
    "value": VoyagerValueWarning,
    "schema": VoyagerSchemaWarning,
    "query": VoyagerQueryWarning,
    "driver": VoyagerDriverWarning,
    "bridge": VoyagerDriverWarning,
    "tx": VoyagerTxWarning,
}


def _format_sentence(text: str, *, multiline_verbatim: bool = False) -> str:
    """Normalizes sentence punctuation without eating ellipses or ending `?`/`!`/quotes."""
    stripped = text.strip()
    if not stripped:
        return ""
    if multiline_verbatim and "\n" in stripped:
        return stripped
    if stripped.endswith("."):
        stripped = stripped[:-1]
    if not stripped:
        return ""
    if stripped.endswith(("?", "!")):
        return stripped
    # A closing quote/backtick ends a quoted name, not the sentence, so it still gets a
    # period unless the quoted text itself ends with sentence punctuation.
    if stripped.endswith(("`", "'", '"')) and stripped[:-1].endswith((".", "?", "!")):
        return stripped
    return f"{stripped}."


def format_diagnostic(
    code: str,
    message: str,
    *,
    cause: str | None = None,
    fix: str | None = None,
    docs_url: str | None = None,
) -> str:
    """Formats a diagnostic message following Voyager's standard message anatomy.

    Order: `[CODE] <what happened>. Cause: <why>. Fix: <how to fix it>. (<docs_url>)`
    Multi-line bodies are separated from trailing `Cause:`/`Fix:` sections by a newline.
    """
    body = _format_sentence(message, multiline_verbatim=True)
    header = f"[{code}] {body}" if body else f"[{code}]"
    tail: list[str] = []
    if cause and cause.strip():
        tail.append(f"Cause: {_format_sentence(cause)}")
    if fix and fix.strip():
        tail.append(f"Fix: {_format_sentence(fix)}")
    if docs_url:
        tail.append(f"Docs: {docs_url}")
    if not tail:
        return header
    separator = "\n" if "\n" in body else " "
    return f"{header}{separator}{' '.join(tail)}"


_DEFERRED_WARNINGS: contextvars.ContextVar[list[tuple[Any, ...]] | None] = contextvars.ContextVar(
    "voyager_deferred_warnings", default=None
)
_CALLER_LOCATION_OVERRIDE: contextvars.ContextVar[tuple[str, int, str] | None] = (
    contextvars.ContextVar("voyager_caller_location", default=None)
)


def capture_caller_location() -> tuple[str, int, str] | None:
    """Captures `(filename, lineno, module)` of the first stack frame outside `voyager_ogm`."""
    override = _CALLER_LOCATION_OVERRIDE.get()
    if override is not None:
        return override
    frame = inspect.currentframe()
    try:
        level = 0
        while frame is not None:
            mod_name = frame.f_globals.get("__name__", "")
            if level >= 1 and mod_name != "voyager_ogm" and not mod_name.startswith("voyager_ogm."):
                return (frame.f_code.co_filename, frame.f_lineno, mod_name)
            frame = frame.f_back
            level += 1
        return None
    finally:
        del frame


_F = TypeVar("_F", bound=Callable[..., Any])


def _mark_coroutine_function(fn: _F) -> _F:
    """Marks a sync wrapper returning a coroutine as a coroutine function."""
    marker = getattr(inspect, "markcoroutinefunction", None)
    if callable(marker):
        return marker(fn)
    if sys.version_info < (3, 12):
        coroutines_mod = getattr(asyncio, "coroutines", None)
        coro_marker = getattr(coroutines_mod, "_is_coroutine", None)
        if coro_marker is not None:
            fn.__dict__["_is_coroutine"] = coro_marker
    return fn


@contextmanager
def with_caller_location(caller: tuple[str, int, str] | None) -> Generator[None, None, None]:
    """Propagates a captured caller location across an async call chain."""
    if caller is None or _CALLER_LOCATION_OVERRIDE.get() is not None:
        yield
        return
    token = _CALLER_LOCATION_OVERRIDE.set(caller)
    try:
        yield
    finally:
        _CALLER_LOCATION_OVERRIDE.reset(token)


@contextmanager
def defer_warnings_for_async() -> Generator[list[tuple[Any, ...]], None, None]:
    """Captures `emit_warning` calls inside a worker thread for re-emission in the caller."""
    bucket: list[tuple[Any, ...]] = []
    token = _DEFERRED_WARNINGS.set(bucket)
    try:
        yield bucket
    finally:
        _DEFERRED_WARNINGS.reset(token)


def flush_deferred_warnings(
    bucket: list[tuple[Any, ...]],
    *,
    caller: tuple[str, int, str] | None = None,
) -> None:
    """Emits warnings captured in a worker thread on the awaiting caller's location."""
    items = list(bucket)
    bucket.clear()
    for code, message, category, area, cause, fix, docs_url in items:
        emit_warning(
            code,
            message,
            category=category,
            area=area,
            cause=cause,
            fix=fix,
            docs_url=docs_url,
            stacklevel=None,
            caller=caller,
        )


def _external_stacklevel() -> int:
    """Returns the `warnings.warn` stacklevel pointing to the first frame outside `voyager_ogm`."""
    frame = inspect.currentframe()
    try:
        level = 0
        while frame is not None:
            mod_name = frame.f_globals.get("__name__", "")
            if level >= 2 and mod_name != "voyager_ogm" and not mod_name.startswith("voyager_ogm."):
                return level
            frame = frame.f_back
            level += 1
        return 2
    finally:
        del frame


def emit_warning(
    code: str,
    message: str,
    *,
    category: type[VoyagerWarning] | None = None,
    area: str | None = None,
    cause: str | None = None,
    fix: str | None = None,
    docs_url: str | None = None,
    stacklevel: int | None = 2,
    caller: tuple[str, int, str] | None = None,
) -> None:
    """Emits a coded Voyager warning formatted with a `[CODE]` prefix.

    Pass ``stacklevel=None`` to automatically point at the first call-stack frame
    outside ``voyager_ogm``, or ``caller`` to attribute the warning to a
    previously captured ``(filename, lineno, module)`` site.
    """
    deferred = _DEFERRED_WARNINGS.get()
    if deferred is not None:
        deferred.append((code, message, category, area, cause, fix, docs_url))
        return
    if category is None:
        category = WARNING_CLASSES_BY_AREA.get(area or "", VoyagerWarning)
    formatted = format_diagnostic(code, message, cause=cause, fix=fix, docs_url=docs_url)
    if caller is not None:
        filename, lineno, mod_name = caller
        warnings.warn_explicit(formatted, category, filename, lineno, module=mod_name)
        return
    resolved_stacklevel = _external_stacklevel() if stacklevel is None else stacklevel
    warnings.warn(formatted, category, stacklevel=resolved_stacklevel)


def emit_driver_option_ignored_warning(
    option: str,
    engine: str,
    *,
    reason: str | None = None,
    caller: tuple[str, int, str] | None = None,
) -> None:
    """Emits a `DRIVER_OPTION_IGNORED` `VoyagerDriverWarning` for an unsupported option."""
    detail = f": {reason}" if reason else ""
    emit_warning(
        "DRIVER_OPTION_IGNORED",
        f"Execution option '{option}' is not supported by engine '{engine}' and was ignored{detail}.",
        category=VoyagerDriverWarning,
        area="driver",
        cause=f"The '{engine}' backend has no wire or driver support for '{option}'.",
        fix=f"Omit '{option}' when executing against '{engine}', or silence DRIVER_OPTION_IGNORED.",
        stacklevel=None,
        caller=caller,
    )


def emit_bridge_cancel_unsupported_warning(
    engine: str,
    *,
    caller: tuple[str, int, str] | None = None,
) -> None:
    """Emits a `BRIDGE_CANCEL_UNSUPPORTED` warning when cancelling an unsupported bridge session."""
    emit_warning(
        "BRIDGE_CANCEL_UNSUPPORTED",
        (
            f"Session.cancel() cannot interrupt in-flight queries on the '{engine}' Python bridge; "
            "cancellation is native-only on this bridge (stream.cancel() stops future pulls only)."
        ),
        category=VoyagerDriverWarning,
        area="driver",
        cause=f"The '{engine}' Python driver bridge has no cross-thread mid-query cancel hook.",
        fix=(
            "Use backend='native' (or backend='auto') for mid-flight cancellation, pass timeout= "
            "to cap execution duration, or use PostgresBridge where Connection.cancel() is supported."
        ),
        stacklevel=None,
        caller=caller,
    )


def silence_warning(code: str) -> None:
    """Silences a specific coded `VoyagerWarning` without affecting other warnings.

    Args:
        code: Symbolic warning code from `WARNING_CODES` (e.g.
            `"DUCKDB_UNION_POLARS_FALLBACK"`).

    Raises:
        ValueError: If `code` is empty, a report-only conformance or migration lint code, or
            not in `WARNING_CODES`.
    """
    if not isinstance(code, str) or not code.strip():
        raise ValueError("silence_warning(code) requires a non-empty warning code string.")
    if code in CONFORMANCE_CODES:
        raise ValueError(
            f"{code!r} is a schema conformance report code, not a Python VoyagerWarning, "
            "so silence_warning() cannot suppress it. Filter ConformanceReport.warnings or "
            "ConformanceReport.errors instead."
        )
    if code in MIGRATION_LINT_CODES:
        raise ValueError(
            f"{code!r} is a migration lint report code, not a Python VoyagerWarning, "
            "so silence_warning() cannot suppress it. Read the migration lint report "
            "(`voyager migrate lint`) instead."
        )
    if code not in WARNING_CODES:
        known_codes = sorted(WARNING_CODES)
        matches = difflib.get_close_matches(code, known_codes, n=1, cutoff=0.6)
        known_list = ", ".join(known_codes)
        if matches:
            raise ValueError(
                f"Unknown warning code {code!r}. Did you mean {matches[0]!r}? "
                f"Known warning codes: {known_list}."
            )
        raise ValueError(f"Unknown warning code {code!r}. Known warning codes: {known_list}.")
    warnings.filterwarnings(
        "ignore",
        message=rf"^\[{re.escape(code)}\]\s",
        category=VoyagerWarning,
    )


_SQLSTATE_RE = re.compile(r"\(SQLSTATE\s+([0-9A-Z]{5})\)")
_NEO4J_CODE_RE = re.compile(
    r"\b(Neo\.(?:ClientError|TransientError|DatabaseError)\.[A-Za-z0-9_]+\.[A-Za-z0-9_]+)\b"
)

_CONNECTION_ERROR_CODES: frozenset[str] = frozenset(
    {
        "INVALID_URI",
        "CONNECTION_FAILED",
        "AUTHENTICATION_FAILED",
        "TLS_ERROR",
        "TIMEOUT",
        "POOL_EXHAUSTED",
    }
)


_MAX_REDACT_CHAIN_DEPTH = 32


def _safe_exc_str(exc: BaseException) -> tuple[str, bool]:
    """Returns ``(str(exc), True)``, or a fallback message and ``False`` if ``__str__`` raises."""
    try:
        return str(exc), True
    except Exception:
        return f"{type(exc).__name__}: <message unavailable>", False


def _build_redacted_standin(
    exc: BaseException,
    redacted_str: str,
    str_ok: bool,
    redacted_args: tuple[Any, ...],
    redacted_cause: BaseException | None,
    redacted_context: BaseException | None,
    redact_fn: Callable[[str], str] = _redact_uri_credentials,
) -> BaseException:
    """Builds a fresh redacted stand-in exception without mutating ``exc``."""
    candidate: BaseException | None = None
    if redacted_args and str_ok:
        try:
            candidate = type(exc)(*redacted_args)
        except Exception:
            candidate = None
    if candidate is not None:
        cand_str, cand_ok = _safe_exc_str(candidate)
        if cand_ok and cand_str == redacted_str and redact_fn(cand_str) == cand_str:
            out: BaseException = candidate
        else:
            out = Exception(f"{type(exc).__name__}: {redacted_str}")
    else:
        fallback = redacted_str if not str_ok else f"{type(exc).__name__}: {redacted_str}"
        out = Exception(fallback)
    out.__cause__ = redacted_cause
    out.__context__ = redacted_context
    out.__suppress_context__ = exc.__suppress_context__
    return out


def _build_redacted_group_standin(
    exc: BaseExceptionGroup[Any],
    redacted_msg: str,
    redacted_str: str,
    str_ok: bool,
    redacted_children: tuple[BaseException, ...],
    redacted_cause: BaseException | None,
    redacted_context: BaseException | None,
    redact_fn: Callable[[str], str] = _redact_uri_credentials,
) -> BaseException:
    """Builds a fresh redacted ``BaseExceptionGroup`` stand-in without mutating ``exc``."""
    children_list = list(redacted_children)
    candidate: BaseException | None = None
    if str_ok:
        try:
            candidate_obj = type(exc)(redacted_msg, children_list)
            if isinstance(candidate_obj, BaseExceptionGroup):
                candidate = candidate_obj
        except Exception:
            candidate = None
    if candidate is not None:
        cand_str, cand_ok = _safe_exc_str(candidate)
        if cand_ok and cand_str == redacted_str and redact_fn(cand_str) == cand_str:
            candidate.__cause__ = redacted_cause
            candidate.__context__ = redacted_context
            candidate.__suppress_context__ = exc.__suppress_context__
            return candidate

    raw_msg = getattr(exc, "message", "")
    fallback_msg = (
        f"{type(exc).__name__}: {redacted_msg}"
        if str_ok and raw_msg
        else (redacted_str if not str_ok else f"{type(exc).__name__}: {redacted_str}")
    )
    try:
        exc_children = [child for child in children_list if isinstance(child, Exception)]
        if len(exc_children) == len(children_list):
            out: BaseException = ExceptionGroup(fallback_msg, exc_children)
        else:
            out = BaseExceptionGroup(fallback_msg, children_list)
    except Exception:
        fallback = redacted_str if not str_ok else f"{type(exc).__name__}: {redacted_str}"
        out = Exception(fallback)
    out.__cause__ = redacted_cause
    out.__context__ = redacted_context
    out.__suppress_context__ = exc.__suppress_context__
    return out


def _redact_leaf(
    exc: BaseException,
    redact_fn: Callable[[str], str] = _redact_uri_credentials,
) -> BaseException:
    """Redacts a single exception node and drops any deeper cause/context/group links."""
    raw_str, str_ok = _safe_exc_str(exc)
    redacted_str = redact_fn(raw_str)
    if isinstance(exc, BaseExceptionGroup):
        fallback = redacted_str if not str_ok else f"{type(exc).__name__}: {redacted_str}"
        out = Exception(fallback)
        out.__suppress_context__ = exc.__suppress_context__
        return out
    raw_args = getattr(exc, "args", ())
    redacted_args = tuple(redact_fn(arg) if isinstance(arg, str) else arg for arg in raw_args)
    if (
        redacted_str == raw_str
        and redacted_args == raw_args
        and exc.__cause__ is None
        and exc.__context__ is None
    ):
        return exc
    return _build_redacted_standin(
        exc, redacted_str, str_ok, redacted_args, None, None, redact_fn=redact_fn
    )


def _count_truncated_links(
    root: BaseException,
    memo: dict[int, BaseException],
    in_progress: set[int],
) -> int:
    """Counts unvisited descendant nodes reachable from ``root``."""
    seen: set[int] = {id(root)}
    pending: list[BaseException] = []
    if root.__cause__ is not None:
        pending.append(root.__cause__)
    if root.__context__ is not None:
        pending.append(root.__context__)
    if isinstance(root, BaseExceptionGroup):
        pending.extend(root.exceptions)
    count = 0
    while pending:
        cur = pending.pop()
        cur_id = id(cur)
        if cur_id in seen or cur_id in memo or cur_id in in_progress:
            continue
        seen.add(cur_id)
        count += 1
        if cur.__cause__ is not None:
            pending.append(cur.__cause__)
        if cur.__context__ is not None:
            pending.append(cur.__context__)
        if isinstance(cur, BaseExceptionGroup):
            pending.extend(cur.exceptions)
    return count


def _redact_truncated_leaf(
    exc: BaseException,
    memo: dict[int, BaseException],
    in_progress: set[int],
    redact_fn: Callable[[str], str] = _redact_uri_credentials,
) -> BaseException:
    """Redacts a node at the chain-depth cap and attaches a truncation marker leaf."""
    remaining = _count_truncated_links(exc, memo, in_progress)
    if remaining == 0:
        if isinstance(exc, BaseExceptionGroup):
            return _redact_leaf(exc, redact_fn=redact_fn)
        raw_cause = exc.__cause__
        raw_context = exc.__context__
        redacted_cause = memo.get(id(raw_cause)) if raw_cause is not None else None
        redacted_context = memo.get(id(raw_context)) if raw_context is not None else None
        if redacted_cause is None and redacted_context is None:
            return _redact_leaf(exc, redact_fn=redact_fn)
        raw_str, str_ok = _safe_exc_str(exc)
        redacted_str = redact_fn(raw_str)
        raw_args = getattr(exc, "args", ())
        redacted_args = tuple(redact_fn(arg) if isinstance(arg, str) else arg for arg in raw_args)
        return _build_redacted_standin(
            exc,
            redacted_str,
            str_ok,
            redacted_args,
            redacted_cause,
            redacted_context,
            redact_fn=redact_fn,
        )

    trunc_leaf = RuntimeError(f"... {remaining} further links truncated")
    raw_str, str_ok = _safe_exc_str(exc)
    redacted_str = redact_fn(raw_str)

    def _resolve_truncated_ref(ref: BaseException | None) -> BaseException | None:
        if ref is None:
            return None
        ref_id = id(ref)
        if ref_id in memo:
            return memo[ref_id]
        if ref_id in in_progress:
            return None
        return trunc_leaf

    redacted_cause = _resolve_truncated_ref(exc.__cause__)
    redacted_context = _resolve_truncated_ref(exc.__context__)

    if isinstance(exc, BaseExceptionGroup):
        raw_msg = getattr(exc, "message", "")
        redacted_msg = redact_fn(raw_msg) if isinstance(raw_msg, str) else ""
        has_group_children = any(
            id(sub) not in memo and id(sub) not in in_progress for sub in exc.exceptions
        )
        redacted_children = tuple(
            memo[id(sub)]
            if id(sub) in memo
            else (trunc_leaf if has_group_children else _redact_leaf(sub, redact_fn=redact_fn))
            for sub in exc.exceptions
        )
        # Collapse duplicate trunc_leaf placeholders when multiple group children were cut.
        if has_group_children:
            deduped: list[BaseException] = []
            saw_trunc = False
            for child in redacted_children:
                if child is trunc_leaf:
                    if not saw_trunc:
                        deduped.append(child)
                        saw_trunc = True
                else:
                    deduped.append(child)
            redacted_children = tuple(deduped)
        return _build_redacted_group_standin(
            exc,
            redacted_msg,
            redacted_str,
            str_ok,
            redacted_children,
            redacted_cause,
            redacted_context,
            redact_fn=redact_fn,
        )

    raw_args = getattr(exc, "args", ())
    redacted_args = tuple(redact_fn(arg) if isinstance(arg, str) else arg for arg in raw_args)
    return _build_redacted_standin(
        exc,
        redacted_str,
        str_ok,
        redacted_args,
        redacted_cause,
        redacted_context,
        redact_fn=redact_fn,
    )


def _redact_exception(exc: BaseException, *, redact_dsn: bool = False) -> BaseException:
    """Returns a redacted stand-in exception if ``exc`` (or its chain/group) exposes credentials.

    Walks ``__cause__``, ``__context__``, and ``BaseExceptionGroup.exceptions`` iteratively
    up to ``_MAX_REDACT_CHAIN_DEPTH`` (32) links. Nodes beyond that cap are replaced with a
    redacted leaf and a final ``RuntimeError("... N further links truncated")`` leaf at the cut.
    """
    redact_fn = _redact_connection_credentials if redact_dsn else _redact_uri_credentials
    memo: dict[int, BaseException] = {}
    in_progress: set[int] = set()
    truncated_leaves: dict[int, BaseException] = {}
    stack: list[tuple[BaseException, int, bool]] = [(exc, 0, False)]

    def _resolve_child(ref: BaseException | None) -> BaseException | None:
        if ref is None:
            return None
        ref_id = id(ref)
        if ref_id in memo:
            return memo[ref_id]
        if ref_id in truncated_leaves:
            return truncated_leaves[ref_id]
        if ref_id in in_progress:
            truncated_leaves[ref_id] = _redact_leaf(ref, redact_fn=redact_fn)
        else:
            truncated_leaves[ref_id] = _redact_truncated_leaf(
                ref, memo, in_progress, redact_fn=redact_fn
            )
        return truncated_leaves[ref_id]

    while stack:
        node, depth, children_done = stack.pop()
        node_id = id(node)
        if not children_done:
            if node_id in memo or node_id in in_progress:
                continue
            if depth >= _MAX_REDACT_CHAIN_DEPTH:
                if (
                    node.__cause__ is None
                    and node.__context__ is None
                    and not isinstance(node, BaseExceptionGroup)
                ):
                    memo[node_id] = _redact_leaf(node, redact_fn=redact_fn)
                continue
            in_progress.add(node_id)
            stack.append((node, depth, True))
            if isinstance(node, BaseExceptionGroup):
                for sub in reversed(node.exceptions):
                    sub_id = id(sub)
                    if sub_id not in memo and sub_id not in in_progress:
                        stack.append((sub, depth + 1, False))
            raw_context = node.__context__
            if raw_context is not None:
                ctx_id = id(raw_context)
                if ctx_id not in memo and ctx_id not in in_progress:
                    stack.append((raw_context, depth + 1, False))
            raw_cause = node.__cause__
            if raw_cause is not None:
                cause_id = id(raw_cause)
                if cause_id not in memo and cause_id not in in_progress:
                    stack.append((raw_cause, depth + 1, False))
        else:
            in_progress.discard(node_id)
            if node_id in memo:
                continue
            raw_cause = node.__cause__
            raw_context = node.__context__
            redacted_cause = _resolve_child(raw_cause)
            redacted_context = _resolve_child(raw_context)
            raw_str, str_ok = _safe_exc_str(node)
            redacted_str = redact_fn(raw_str)
            if isinstance(node, BaseExceptionGroup):
                raw_children = node.exceptions
                redacted_children = tuple(
                    resolved
                    for sub in raw_children
                    if (resolved := _resolve_child(sub)) is not None
                )
                raw_msg = getattr(node, "message", "")
                redacted_msg = redact_fn(raw_msg) if isinstance(raw_msg, str) else ""
                raw_args = getattr(node, "args", ())
                redacted_args = tuple(
                    redact_fn(arg) if isinstance(arg, str) else arg for arg in raw_args
                )
                children_unchanged = len(redacted_children) == len(raw_children) and all(
                    red is orig for red, orig in zip(redacted_children, raw_children, strict=True)
                )
                if (
                    redacted_str == raw_str
                    and redacted_msg == raw_msg
                    and redacted_args == raw_args
                    and redacted_cause is raw_cause
                    and redacted_context is raw_context
                    and children_unchanged
                ):
                    memo[node_id] = node
                else:
                    memo[node_id] = _build_redacted_group_standin(
                        node,
                        redacted_msg,
                        redacted_str,
                        str_ok,
                        redacted_children,
                        redacted_cause,
                        redacted_context,
                        redact_fn=redact_fn,
                    )
                continue
            raw_args = getattr(node, "args", ())
            redacted_args = tuple(
                redact_fn(arg) if isinstance(arg, str) else arg for arg in raw_args
            )
            if (
                redacted_str == raw_str
                and redacted_args == raw_args
                and redacted_cause is raw_cause
                and redacted_context is raw_context
            ):
                memo[node_id] = node
            else:
                memo[node_id] = _build_redacted_standin(
                    node,
                    redacted_str,
                    str_ok,
                    redacted_args,
                    redacted_cause,
                    redacted_context,
                    redact_fn=redact_fn,
                )

    memoized = memo.get(id(exc))
    return memoized if memoized is not None else _redact_leaf(exc, redact_fn=redact_fn)


def extract_native_error_code(exc: BaseException) -> str | None:
    """Extracts a database-native error code (SQLSTATE or Neo4j status) from a driver exception.

    Returns ``None`` if no native diagnostic code is available. Never inspects or returns
    credentials, URIs, or query parameter values.
    """
    for attr in ("sqlstate", "pgcode"):
        val = getattr(exc, attr, None)
        if isinstance(val, str):
            stripped = val.strip()
            if stripped and stripped not in DIAGNOSTIC_CODES:
                return stripped

    diag = getattr(exc, "diag", None)
    if diag is not None:
        diag_state = getattr(diag, "sqlstate", None)
        if isinstance(diag_state, str):
            stripped = diag_state.strip()
            if stripped and stripped not in DIAGNOSTIC_CODES:
                return stripped

    if not isinstance(exc, VoyagerError):
        code_attr = getattr(exc, "code", None)
        if isinstance(code_attr, str):
            stripped = code_attr.strip()
            if (
                stripped
                and stripped not in DIAGNOSTIC_CODES
                and _NEO4J_CODE_RE.fullmatch(stripped) is not None
            ):
                return stripped

    text, _ = _safe_exc_str(exc)
    pg_match = _SQLSTATE_RE.search(text)
    if pg_match is not None:
        return pg_match.group(1)
    neo_match = _NEO4J_CODE_RE.search(text)
    if neo_match is not None:
        return neo_match.group(1)
    return None


def _line_column_from_offset(statement: str, offset: int) -> tuple[int, int]:
    """Returns 1-based line and column values for a 0-based character offset."""
    offset = max(0, min(offset, len(statement)))
    before = statement[:offset]
    return before.count("\n") + 1, len(before.rsplit("\n", 1)[-1]) + 1


def _error_statement_hint_position(
    exc: BaseException,
    statement: str | None,
) -> tuple[str | None, str | None, dict[str, int | None] | None]:
    """Extracts statement, hint and source position from a driver exception's diagnostics."""
    diag = getattr(exc, "diag", None)
    hint = getattr(diag, "message_hint", None) or getattr(exc, "hint", None)
    if hint is not None and not isinstance(hint, str):
        hint = None
    resolved_statement = statement
    if resolved_statement is None:
        for attr in ("statement", "query"):
            candidate = getattr(exc, attr, None)
            if isinstance(candidate, str) and candidate:
                resolved_statement = candidate
                break
    if resolved_statement is None:
        resolved_statement = getattr(exc, "_query", None)
        if not isinstance(resolved_statement, str):
            resolved_statement = None

    raw_position = getattr(diag, "statement_position", None)
    if raw_position is None:
        raw_position = getattr(exc, "position", None)
    position: dict[str, int | None] | None = None
    if isinstance(raw_position, dict):
        position = {
            "offset": raw_position.get("offset"),
            "line": raw_position.get("line"),
            "column": raw_position.get("column"),
        }
    elif raw_position is not None:
        try:
            # PostgreSQL reports a 1-based character offset; store 0-based offsets.
            offset = max(0, int(raw_position) - 1)
        except (TypeError, ValueError):
            offset = None
        if offset is not None:
            line: int | None = None
            column: int | None = None
            if resolved_statement is not None:
                line, column = _line_column_from_offset(resolved_statement, offset)
            position = {"offset": offset, "line": line, "column": column}
    return resolved_statement, hint, position


def wrap_driver_error(
    exc: BaseException,
    *,
    code: str = "EXECUTION_ERROR",
    message: str | None = None,
    cause: str | None = None,
    fix: str | None = None,
    engine: str | None = None,
    backend: str | None = None,
    dialect: str | None = None,
    extra_context: dict[str, Any] | None = None,
    redact_dsn: bool | None = None,
    statement: str | None = None,
) -> VoyagerError:
    """Wraps a driver exception in a `VoyagerError` with `__cause__` and structured `.context`.

    Automatically extracts `native_code` (SQLSTATE or Neo4j status code) from ``exc`` when
    present, and fills ``err.statement``, ``err.hint`` and ``err.position`` from the optional
    ``statement`` argument and the driver diagnostic fields. When ``exc`` contains URI credentials (or libpq key/value DSN passwords on
    connection/constructor errors), ``__cause__`` is replaced with a redacted stand-in and
    ``__suppress_context__`` is set so tracebacks do not leak secrets. Callers inside an
    ``except`` block should raise the returned error outside the ``except`` block with
    ``raise err from err.__cause__`` (not ``from exc``) so Python does not attach the raw
    exception to ``err.__context__``.
    """
    ctx: dict[str, Any] = {}
    if engine is not None:
        ctx["engine"] = engine
    if backend is not None:
        ctx["backend"] = backend
    if dialect is not None:
        ctx["dialect"] = dialect
    native_code = extract_native_error_code(exc)
    if native_code is not None:
        ctx["native_code"] = native_code
    if extra_context:
        ctx.update(extra_context)

    use_dsn_redaction = (code in _CONNECTION_ERROR_CODES) if redact_dsn is None else redact_dsn
    redact_fn = _redact_connection_credentials if use_dsn_redaction else _redact_uri_credentials
    if message is not None:
        summary = message
    else:
        raw_summary, _ = _safe_exc_str(exc)
        summary = redact_fn(raw_summary)
    formatted = format_diagnostic(code, summary, cause=cause, fix=fix) if code else summary
    err_class = _error_class_for_code(code)
    err: VoyagerError = err_class(formatted, code=code, context=ctx, docs_url=None)
    resolved_statement, hint, position = _error_statement_hint_position(exc, statement)
    err.statement = redact_fn(resolved_statement) if resolved_statement is not None else None
    err.hint = redact_fn(hint) if hint is not None else None
    err.position = position
    cause_exc = _redact_exception(exc, redact_dsn=use_dsn_redaction)
    err.__cause__ = cause_exc
    if cause_exc is not exc:
        err.__suppress_context__ = True
    return err


def _transaction_error(
    message: str,
    *,
    engine: str | None = None,
    backend: str | None = "bridge",
) -> VoyagerTransactionError:
    """Builds a coded `VoyagerTransactionError` (`TRANSACTION_ERROR`)."""
    ctx: dict[str, Any] = {}
    if engine is not None:
        ctx["engine"] = engine
    if backend is not None:
        ctx["backend"] = backend
    return VoyagerTransactionError(message, code="TRANSACTION_ERROR", context=ctx)


__all__ = [
    "CONFORMANCE_CODES",
    "DIAGNOSTIC_CODES",
    "ERROR_CODES",
    "AmbiguousModelError",
    "FieldConstraintError",
    "MIGRATION_LINT_CODES",
    "ReadOnlyViolation",
    "SchemaValidationError",
    "VoyagerDriverWarning",
    "VoyagerError",
    "VoyagerInputValueError",
    "VoyagerMigrationWarning",
    "VoyagerQueryWarning",
    "VoyagerRuntimeError",
    "VoyagerSchemaWarning",
    "VoyagerTransactionError",
    "VoyagerTxWarning",
    "VoyagerValueWarning",
    "VoyagerWarning",
    "WARNING_CLASSES_BY_AREA",
    "WARNING_CODES",
    "emit_warning",
    "extract_native_error_code",
    "format_diagnostic",
    "silence_warning",
    "wrap_driver_error",
]
