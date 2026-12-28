"""DuckDB bridge implementations with zero-copy Arrow and Polars output."""

from __future__ import annotations

import asyncio
import datetime
import json
import math
import re
import time
import uuid
import warnings
from collections.abc import Callable, Coroutine, Mapping, Sequence
from decimal import Decimal
from typing import Any

import polars as pl

from voyager_ogm._voyager_rs import (
    DuckDbStatementInfo,
    duckdb_analyze_statement,
)
from voyager_ogm.bridges._duckdb_arrow import (
    _DUCKDB_JSON_TYPE_IDS,
    _DUCKDB_TIMETZ_TYPE_IDS,
    _duckdb_array_child_dtype,
    _duckdb_arrow_batch_to_canonical,
    _duckdb_arrow_table_to_canonical,
    _duckdb_complete_pending,
    _duckdb_description_has_interval,
    _duckdb_description_has_timetz,
    _duckdb_description_has_union_json,
    _duckdb_list_child_dtype,
    _duckdb_quote_identifier,
    _duckdb_relation_description,
    _duckdb_rows_to_arrow,
    _duckdb_timetz_projection,
    _duckdb_type_children_map,
    _duckdb_type_has,
    _duckdb_type_id,
    _parse_duckdb_timetz_python,
)
from voyager_ogm.bridges._governance import enforce_duckdb_read_only
from voyager_ogm.bridges.base import (
    BridgeResult,
    BridgeStreamChunk,
    BufferedBridgeStream,
    BulkExecutionResult,
    ServerInfo,
    SyncBridgeStreamAsAsync,
    validate_graph_name,
    validate_pagination_parameters,
)
from voyager_ogm.codecs import (
    arrow_table_to_polars,
    is_month_day_nano_interval,
    mdn_to_duration,
    records_to_polars,
)
from voyager_ogm.entities import json_default
from voyager_ogm.errors import (
    ReadOnlyViolation,
    VoyagerInputValueError,
    VoyagerTxWarning,
    _mark_coroutine_function,
    _transaction_error,
    capture_caller_location,
    defer_warnings_for_async,
    emit_warning,
    flush_deferred_warnings,
)
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.types import Duration, Json


def _bulk_read_only_error() -> ReadOnlyViolation:
    """Builds the coded error for bulk writes on a read-only bridge."""
    return ReadOnlyViolation(
        "bulk execution is not allowed in read-only mode",
        code="READ_ONLY_VIOLATION",
        context={"engine": "duckdb", "layer": "bridge"},
    )


#: Cypher bulk plans that DuckDB cannot parse; ingest them as relational rows instead.
_CYPHER_BULK_STATEMENT_PATTERN = re.compile(r"^\s*UNWIND\b", re.IGNORECASE)

#: Relationship path in a bulk plan whose edge table the fallback must populate.
_BULK_RELATIONSHIP_PATTERN = re.compile(
    r"-\s*\[\s*[A-Za-z0-9_]*\s*:\s*([A-Za-z0-9_]+)\s*\]\s*(?:->|<-)", re.IGNORECASE
)

#: Endpoint value keys carried by a bulk relationship batch.
_BULK_FROM_PATTERN = re.compile(r"row\.from_([A-Za-z0-9_]+)", re.IGNORECASE)
_BULK_TO_PATTERN = re.compile(r"row\.to_([A-Za-z0-9_]+)", re.IGNORECASE)

#: Bulk MERGE clause marker.
_BULK_MERGE_PATTERN = re.compile(r"\bMERGE\s*\(", re.IGNORECASE)


def _bulk_statement_tokens(statement: str) -> list[tuple[str, str]]:
    """Tokenizes a compiled bulk plan into identifiers and symbols.

    Identifiers follow the compiler's Unicode rule and accept backtick- or
    double-quote-quoted names with doubled-quote escapes.
    """
    tokens: list[tuple[str, str]] = []
    index = 0
    length = len(statement)
    while index < length:
        char = statement[index]
        if char.isspace():
            index += 1
            continue
        if char in ("`", '"'):
            quote = char
            end = index + 1
            name: list[str] = []
            while end < length:
                if statement[end] == quote:
                    if end + 1 < length and statement[end + 1] == quote:
                        name.append(quote)
                        end += 2
                        continue
                    end += 1
                    break
                name.append(statement[end])
                end += 1
            tokens.append(("ident", "".join(name)))
            index = end
            continue
        if char == "'":
            end = index + 1
            while end < length:
                if statement[end] == "'":
                    if end + 1 < length and statement[end + 1] == "'":
                        end += 2
                        continue
                    end += 1
                    break
                end += 1
            tokens.append(("string", statement[index:end]))
            index = end
            continue
        if char == "_" or char.isalpha():
            end = index + 1
            while end < length and (statement[end] == "_" or statement[end].isalnum()):
                end += 1
            tokens.append(("ident", statement[index:end]))
            index = end
            continue
        if char.isdigit():
            end = index + 1
            while end < length and (statement[end].isalnum() or statement[end] in "._"):
                end += 1
            tokens.append(("number", statement[index:end]))
            index = end
            continue
        tokens.append(("sym", char))
        index += 1
    return tokens


def _bulk_is_ident(tokens: Sequence[tuple[str, str]], index: int, word: str) -> bool:
    return (
        0 <= index < len(tokens)
        and tokens[index][0] == "ident"
        and tokens[index][1].upper() == word.upper()
    )


def _bulk_is_sym(tokens: Sequence[tuple[str, str]], index: int, symbol: str) -> bool:
    return 0 <= index < len(tokens) and tokens[index] == ("sym", symbol)


def _bulk_split_top_level(
    tokens: Sequence[tuple[str, str]], separator: str = ","
) -> list[list[tuple[str, str]]]:
    segments: list[list[tuple[str, str]]] = []
    current: list[tuple[str, str]] = []
    depth = 0
    for token in tokens:
        kind, value = token
        if kind == "sym" and value in "([{":
            depth += 1
        elif kind == "sym" and value in ")]}":
            depth = max(0, depth - 1)
        elif kind == "sym" and value == separator and depth == 0:
            segments.append(current)
            current = []
            continue
        current.append(token)
    segments.append(current)
    return segments


def _bulk_last_ident(tokens: Sequence[tuple[str, str]]) -> str | None:
    for kind, value in reversed(tokens):
        if kind == "ident":
            return value
    return None


def _bulk_clause_boundary(tokens: Sequence[tuple[str, str]], index: int) -> bool:
    if index > 0 and tokens[index - 1] == ("sym", "."):
        return False
    if _bulk_is_sym(tokens, index, "$") and _bulk_is_sym(tokens, index + 1, "$"):
        return True
    return _bulk_is_ident(tokens, index, "RETURN") or (
        _bulk_is_ident(tokens, index, "ON")
        and (
            _bulk_is_ident(tokens, index + 1, "CREATE")
            or _bulk_is_ident(tokens, index + 1, "MATCH")
        )
    )


def _bulk_node_label(statement: str) -> str | None:
    """Returns the storage label from a compiled bulk node upsert statement."""
    tokens = _bulk_statement_tokens(statement)
    for index in range(len(tokens) - 2):
        if not (
            (
                _bulk_is_ident(tokens, index, "MERGE")
                or _bulk_is_ident(tokens, index, "CREATE")
                or _bulk_is_ident(tokens, index, "INSERT")
                or _bulk_is_ident(tokens, index, "UPSERT")
            )
            and _bulk_is_sym(tokens, index + 1, "(")
        ):
            continue
        cursor = index + 2
        if (
            cursor < len(tokens)
            and tokens[cursor][0] == "ident"
            and not _bulk_is_sym(tokens, cursor + 1, "(")
        ):
            cursor += 1
        if not _bulk_is_sym(tokens, cursor, ":"):
            continue
        cursor += 1
        if cursor < len(tokens) and tokens[cursor][0] == "ident":
            return tokens[cursor][1]
    return None


def _bulk_merge_properties(statement: str) -> tuple[list[str], list[str]]:
    """Returns the MERGE key columns and ON MATCH SET properties from a bulk plan."""
    tokens = _bulk_statement_tokens(statement)
    merge_key_cols: list[str] = []
    on_match_cols: list[str] = []
    for index in range(len(tokens) - 1):
        if not (_bulk_is_ident(tokens, index, "MERGE") and _bulk_is_sym(tokens, index + 1, "(")):
            continue
        depth = 1
        cursor = index + 2
        while cursor < len(tokens) and depth > 0:
            if _bulk_is_sym(tokens, cursor, "("):
                depth += 1
            elif _bulk_is_sym(tokens, cursor, ")"):
                depth -= 1
            elif depth == 1 and _bulk_is_sym(tokens, cursor, "{"):
                brace_depth = 1
                end = cursor + 1
                while end < len(tokens) and brace_depth > 0:
                    if _bulk_is_sym(tokens, end, "{"):
                        brace_depth += 1
                    elif _bulk_is_sym(tokens, end, "}"):
                        brace_depth -= 1
                    end += 1
                for segment in _bulk_split_top_level(tokens[cursor + 1 : end - 1]):
                    colon = next(
                        (pos for pos, token in enumerate(segment) if token == ("sym", ":")),
                        None,
                    )
                    if colon is None:
                        continue
                    prop = _bulk_last_ident(segment[:colon])
                    rhs = segment[colon + 1 :]
                    if (
                        prop is not None
                        and len(rhs) == 3
                        and _bulk_is_ident(rhs, 0, "row")
                        and _bulk_is_sym(rhs, 1, ".")
                        and rhs[2][0] == "ident"
                        and prop == rhs[2][1]
                        and prop not in merge_key_cols
                    ):
                        merge_key_cols.append(prop)
                cursor = end
                continue
            cursor += 1
        break
    for index in range(len(tokens) - 2):
        if not (
            _bulk_is_ident(tokens, index, "ON")
            and _bulk_is_ident(tokens, index + 1, "MATCH")
            and _bulk_is_ident(tokens, index + 2, "SET")
        ):
            continue
        cursor = index + 3
        clause_depth = 0
        clause: list[tuple[str, str]] = []
        while cursor < len(tokens):
            if clause_depth == 0 and _bulk_clause_boundary(tokens, cursor):
                break
            kind, value = tokens[cursor]
            if kind == "sym" and value in "([{":
                clause_depth += 1
            elif kind == "sym" and value in ")]}":
                clause_depth = max(0, clause_depth - 1)
            clause.append(tokens[cursor])
            cursor += 1
        for segment in _bulk_split_top_level(clause):
            depth = 0
            equals = None
            for pos, (kind, value) in enumerate(segment):
                if kind == "sym":
                    if value in "([{":
                        depth += 1
                    elif value in ")]}":
                        depth = max(0, depth - 1)
                    elif value == "=" and depth == 0:
                        equals = pos
                        break
            if equals is None:
                continue
            prop = _bulk_last_ident(segment[:equals])
            if prop is not None and prop not in on_match_cols:
                on_match_cols.append(prop)
        break
    return merge_key_cols, on_match_cols


#: Bound parameters: a mapping of names, or a sequence for DB-API positional ``?``.
DuckDbParameters = Mapping[str, Any] | Sequence[Any]

#: Cached DuckDB analyses. Statement text fully determines every field, so the
#: cache is keyed by text and bounded like the PostgreSQL bridge rewrite cache.
_ANALYSIS_CACHE: dict[str, DuckDbStatementInfo] = {}
_ANALYSIS_CACHE_LIMIT = 256


def _analyze_statement(statement: str) -> DuckDbStatementInfo:
    """Returns the cached lexical analysis of ``statement``.

    Raises:
        VoyagerError: With ``UNTERMINATED_QUERY_TEXT`` when the statement ends
            inside a string, dollar quote, quoted identifier, or block comment.
    """
    analysis = _ANALYSIS_CACHE.get(statement)
    if analysis is not None:
        return analysis
    analysis = duckdb_analyze_statement(statement)
    if len(_ANALYSIS_CACHE) >= _ANALYSIS_CACHE_LIMIT:
        _ANALYSIS_CACHE.clear()
    _ANALYSIS_CACHE[statement] = analysis
    return analysis


def _maybe_property_graph_ddl_analysis(statement: str) -> DuckDbStatementInfo | None:
    """Returns the analysis for a single property-graph DDL statement.

    Paths that did not lex every statement in the base implementation use this
    before routing to the property-graph-DDL branch. Every other input, including
    lexer errors, returns ``None`` so the base code path is unchanged.
    """
    if _CYPHER_BULK_STATEMENT_PATTERN.match(statement):
        return None
    if not (
        re.search(r"\bPROPERTY\b", statement, re.IGNORECASE)
        and re.search(r"\bGRAPH\b", statement, re.IGNORECASE)
    ):
        return None
    try:
        analysis = _analyze_statement(statement)
    except Exception:
        return None
    return analysis if analysis.property_graph_ddl else None


def _statement_needs_relation(statement: str, analysis: DuckDbStatementInfo | None = None) -> bool:
    """Returns whether ``statement`` must use ``con.sql()`` instead of ``con.execute()``."""
    return (analysis or _analyze_statement(statement)).needs_relation


def _is_replayable_read(statement: str, analysis: DuckDbStatementInfo | None = None) -> bool:
    """Returns whether a read is free of row/sequence side effects.

    Only used for the rare read whose result contains both ``TIMETZ`` and
    ``INTERVAL`` (and whose SQL did not name either type): re-reading it once
    through ``con.sql()`` keeps the TIMETZ offset *and* calendar INTERVAL months,
    which a single DB-API cursor cannot expose together. DML is never replayed.
    """
    return (analysis or _analyze_statement(statement)).is_replayable_read


def _duckpgq_error_message(cause: BaseException) -> str:
    """Builds the actionable error shown when DuckPGQ cannot be loaded."""
    return (
        "SQL/PGQ queries on DuckDB require the DuckPGQ extension, but it could not be "
        "loaded. Install it with `INSTALL duckpgq FROM community;` and then run "
        "`LOAD duckpgq;` on the connection (Voyager does the `LOAD` for you once per "
        "connection), or create the Session with install_duckpgq=True so Voyager "
        "installs it first. "
        f"The DuckDB error was: {cause}"
    )


def _encode_duckdb_literal(v: Any) -> str:
    """Encodes a Python value as a valid SQL literal for DuckDB / DuckPGQ.

    Handles str with proper quoting, int, float (including nan/inf), bool, None,
    date/datetime/time, list/tuple, and dict/map. Raises TypeError for unsupported types.
    """
    return _encode_duckdb_literal_impl(v, cast_float=False)


def _encode_duckdb_literal_impl(v: Any, *, cast_float: bool) -> str:
    """Encodes a SQL literal, optionally casting finite Python floats to DOUBLE."""
    if isinstance(v, Json):
        return _encode_duckdb_literal_impl(v.value, cast_float=cast_float)
    if v is None:
        return "NULL"
    if isinstance(v, bool):
        return "TRUE" if v else "FALSE"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, float):
        if math.isnan(v):
            return "'nan'::DOUBLE"
        if math.isinf(v):
            return "'inf'::DOUBLE" if v > 0 else "'-inf'::DOUBLE"
        if cast_float:
            # Text cast keeps the sign of `-0.0` (a numeric literal loses it).
            return f"CAST('{repr(v)}' AS DOUBLE)"
        return repr(v)
    if isinstance(v, Decimal):
        if v.is_nan():
            return "'nan'::DOUBLE"
        if v.is_infinite():
            return "'inf'::DOUBLE" if v > 0 else "'-inf'::DOUBLE"
        return str(v)
    if isinstance(v, str):
        escaped = v.replace("'", "''")
        return f"'{escaped}'"
    if isinstance(v, datetime.datetime):
        if v.tzinfo is not None:
            return f"TIMESTAMPTZ '{v.isoformat(sep=' ')}'"
        return f"TIMESTAMP '{v.isoformat(sep=' ')}'"
    if isinstance(v, datetime.date):
        return f"DATE '{v.isoformat()}'"
    if isinstance(v, datetime.time):
        return f"TIME '{v.isoformat()}'"
    if isinstance(v, (list, tuple)):
        items = [_encode_duckdb_literal_impl(elem, cast_float=cast_float) for elem in v]
        return f"[{', '.join(items)}]"
    if isinstance(v, (dict, Mapping)):
        items = [
            f"{_encode_duckdb_literal_impl(k, cast_float=cast_float)}: "
            f"{_encode_duckdb_literal_impl(val, cast_float=cast_float)}"
            for k, val in v.items()
        ]
        return f"MAP {{{', '.join(items)}}}"
    raise TypeError(
        f"Unsupported parameter type {type(v).__name__} for SQL literal encoding: {v!r}"
    )


def _encode_duckdb_in_tuple(values: Sequence[Any], *, cast_float: bool = False) -> str:
    """Encodes a non-empty Python sequence as a SQL scalar tuple for ``IN``.

    ``x IN [a, b]`` (a DuckDB list) does not propagate a NULL list element
    through ``NOT IN`` like SQL ``IN`` does, so DuckPGQ membership rewrites use
    a scalar tuple (``x IN (a, b)``) instead.
    """
    return (
        "(" + ", ".join(_encode_duckdb_literal_impl(v, cast_float=cast_float) for v in values) + ")"
    )


def _duckdb_json_parameter_keys(statement: str) -> set[str]:
    """Returns parameter names that the statement explicitly casts to ``JSON``."""
    return set(_analyze_statement(statement).json_param_names)


def _duckdb_interval_value(val: Duration) -> Any:
    """Converts a Voyager ``Duration`` to a DuckDB INTERVAL parameter.

    Microsecond-exact durations without calendar months use ``datetime.timedelta``
    so the bridge matches the official client's component normalization.  Other
    values use interval text because DuckDB's INTERVAL keeps calendar months,
    days and microseconds separately.
    """
    if val.months == 0 and val.nanoseconds % 1_000 == 0:
        interval: Any = val.to_timedelta()
    else:
        total_us = val.seconds * 1_000_000 + val.nanoseconds // 1_000
        sign = "-" if total_us < 0 else ""
        abs_us = abs(total_us)
        secs, us = divmod(abs_us, 1_000_000)
        interval = f"{val.months} months {val.days} days {sign}{secs}.{us:06d} seconds"
    try:
        import duckdb

        return duckdb.IntervalValue(interval)
    except ImportError:
        return interval


def _adapt_duckdb_value(val: Any, *, json_target: bool = False) -> Any:
    """Adapts a parameter value for DuckDB binding."""
    if isinstance(val, Duration):
        return _duckdb_interval_value(val)
    if isinstance(val, datetime.time) and not isinstance(val, datetime.datetime):
        offset = val.utcoffset() if val.tzinfo is not None else None
        if offset is not None and offset.days < 0:
            # DuckDB rejects negative-offset datetime.time objects because its
            # binder expects utcoffset().days == 0.  TIMETZ text round-trips.
            return val.isoformat()
        return val
    if json_target and isinstance(val, (dict, list, tuple)):
        return json.dumps(val, default=json_default)
    if isinstance(val, dict):
        return {k: _adapt_duckdb_value(v) for k, v in val.items()}
    if isinstance(val, (list, tuple)):
        return [_adapt_duckdb_value(v) for v in val]
    return val


def _adapt_duckdb_parameters(
    statement: str, params: DuckDbParameters
) -> dict[str, Any] | list[Any]:
    """Adapts statement parameters, serialising values whose target column is JSON.

    A mapping binds named ``$param`` placeholders; a list or tuple binds DB-API
    positional ``?`` placeholders. Both forms are passed through unchanged
    shape-wise, with each value adapted for DuckDB.
    """
    if not params:
        return {} if isinstance(params, Mapping) else []
    if not isinstance(params, Mapping):
        return [_adapt_duckdb_value(value) for value in params]
    json_keys = _duckdb_json_parameter_keys(statement)
    return {
        key: _adapt_duckdb_value(value, json_target=key in json_keys)
        for key, value in params.items()
    }


class DuckDbArrowStream:
    """Pull-based DuckDB stream backed by ``relation.to_arrow_reader(batch_size)``.

    Each batch is returned in canonical Voyager Arrow form (identical to
    ``execute_to_arrow()``), while ``to_dicts()`` decodes the raw DuckDB batch so
    dictionary values match ``execute()`` for ``UUID``, ``JSON``, ``INTERVAL``,
    ``TIMETZ``, and ``HUGEINT`` columns.
    """

    def __init__(
        self,
        reader: Any,
        description: Sequence[Any],
        *,
        cursor: Any = None,
        on_close: Callable[[], None] | None = None,
    ) -> None:
        """Wraps an open DuckDB Arrow record batch reader.

        Args:
            reader: DuckDB ``RecordBatchReader``.
            description: DuckDB relation description with column type objects.
            cursor: Child cursor to close with the reader, or ``None`` inside a transaction.
            on_close: Non-blocking callback run when the stream is closed or dropped.
        """
        self._reader = reader
        self._description = tuple(description)
        self._columns = tuple(str(item[0]) for item in description)
        self._cursor = cursor
        self._on_close = on_close
        self._closed = False

    @property
    def columns(self) -> list[str]:
        """Projected column names."""
        return list(self._columns)

    @property
    def is_server_streaming(self) -> bool:
        """DuckDB streams rows from the Arrow record batch reader."""
        return True

    @property
    def is_closed(self) -> bool:
        """Whether the stream is exhausted or explicitly closed."""
        return self._closed

    def next_batch(self) -> BridgeStreamChunk | None:
        """Pulls the next canonical batch, or returns ``None`` once exhausted."""
        if self._closed:
            return None
        reader = self._reader
        if reader is None:
            self._closed = True
            return None
        try:
            batch = reader.read_next_batch()
        except StopIteration:
            self.close()
            return None
        except BaseException:
            self.close()
            raise
        canonical = _duckdb_arrow_batch_to_canonical(batch, self._description)

        def _decode() -> Sequence[dict[str, Any]]:
            import pyarrow as pa

            return _records_from_duckdb_arrow(self._description, pa.Table.from_batches([batch]))

        return BridgeStreamChunk(
            columns=self._columns,
            arrow_batch=canonical,
            decode_records=_decode,
        )

    def close(self) -> None:
        """Closes the Arrow reader and child cursor. Idempotent."""
        if self._closed:
            return
        self._closed = True
        reader = self._reader
        self._reader = None
        if reader is not None:
            try:
                reader.close()
            except Exception:
                pass
        cursor = self._cursor
        self._cursor = None
        if cursor is not None:
            try:
                cursor.close()
            except Exception:
                pass
        callback = self._on_close
        self._on_close = None
        if callback is not None:
            callback()

    def __del__(self) -> None:
        """Clears local state without blocking I/O when the stream is dropped unclosed."""
        if getattr(self, "_closed", True):
            return
        self._closed = True
        self._reader = None
        self._cursor = None
        callback = getattr(self, "_on_close", None)
        self._on_close = None
        if callback is not None:
            try:
                callback()
            except Exception:
                pass


class DuckDbBridge:
    """Synchronous DuckDB driver bridge with zero-copy Polars / Arrow output.

    Note:
        This bridge has no out-of-band query cancellation hook; use buffered
        stream cancellation or the native backend where supported. Calling
        ``Session.cancel()`` without an active stream emits a warning.
    """

    def __init__(
        self,
        connection: Any,
        graph_name: str | None = None,
        *,
        install_duckpgq: bool = False,
    ) -> None:
        """Initializes DuckDbBridge.

        Args:
            connection: DuckDB connection object.
            graph_name: Optional DuckPGQ property graph name to target.
            install_duckpgq: Install the DuckPGQ extension when it is not already
                available before loading it. Off by default because installing
                downloads the extension from the DuckDB extension repository.
        """
        if graph_name is not None:
            validate_graph_name(graph_name, dialect="duck_pgq")
        self.con = connection
        self._graph_name = graph_name
        self._install_duckpgq = install_duckpgq
        self._read_only = False
        self._duckpgq_loaded = False
        self.dialect = "duck_pgq"

    @property
    def read_only(self) -> bool:
        """Whether this bridge enforces client-side read-only checks."""
        return self._read_only

    @read_only.setter
    def read_only(self, value: bool) -> None:
        enabled = bool(value)
        self._read_only = enabled
        if enabled:
            self._disable_autoinstall_extensions()

    def _disable_autoinstall_extensions(self) -> None:
        """Disables automatic DuckDB extension installation on read-only bridges."""
        execute_fn = getattr(self.con, "execute", None)
        if callable(execute_fn):
            execute_fn("SET autoinstall_known_extensions = false;")

    def _enforce_read_only(self, statement: str) -> None:
        """Applies DuckDB read-only statement policy before and after PGQ rewrite."""
        if self._read_only:
            enforce_duckdb_read_only(statement)

    @property
    def graph_name(self) -> str | None:
        """Configured DuckPGQ property graph name, or None."""
        return self._graph_name

    @graph_name.setter
    def graph_name(self, value: str | None) -> None:
        if value is not None:
            validate_graph_name(value, dialect="duck_pgq")
        self._graph_name = value

    @staticmethod
    def _arrow_table(rel: Any) -> Any | None:
        """Returns a DuckDB relation's Arrow table."""
        method = getattr(rel, "to_arrow_table", None)
        if not callable(method):
            return None
        with warnings.catch_warnings():
            # DuckDB warns that a DB-API result copies rows into Arrow; the
            # result is already materialized here, so this is expected.
            warnings.filterwarnings("ignore", message="Arrow output on a DB-API result.*")
            return method()

    def _duckpgq_is_loaded(self) -> bool:
        """Returns whether DuckPGQ is already loaded on this connection."""
        try:
            row = self.con.execute(
                "SELECT loaded FROM duckdb_extensions() WHERE extension_name = 'duckpgq'"
            ).fetchone()
        except Exception:
            return False
        return bool(row and row[0])

    def set_install_duckpgq(self, install: bool) -> None:
        """Sets whether a missing DuckPGQ extension may be installed when it is first needed.

        Args:
            install: When ``True``, ``INSTALL duckpgq FROM community;`` (which downloads
                the extension) is attempted if ``LOAD duckpgq;`` fails.
        """
        self._install_duckpgq = install

    def _enable_duckpgq_grammar(self, connection: Any | None = None) -> None:
        """Opts ``connection`` (default: the main connection) into DuckPGQ's SQL/PGQ grammar."""
        con = self.con if connection is None else connection
        extensions: list[str] = []
        try:
            row = con.execute("SELECT current_setting('active_grammar_extensions')").fetchone()
        except Exception:
            row = None
        current = row[0] if row else None
        if isinstance(current, (list, tuple)):
            extensions = [str(item) for item in current]
            if "duckpgq" in extensions:
                return
        extensions.append("duckpgq")
        encoded = ", ".join(_encode_duckdb_literal(ext) for ext in extensions)
        con.execute(f"SET active_grammar_extensions = [{encoded}];")

    def ensure_duckpgq(self, install: bool | None = None) -> None:
        """Loads DuckPGQ and its grammar on this connection once.

        Loading is idempotent: a connection the caller already prepared with
        ``LOAD duckpgq;`` is detected and left loaded, and later calls are no-ops.
        On DuckDB 2.0+, SQL/PGQ parsing also requires the per-connection
        ``SET active_grammar_extensions = ['duckpgq'];`` opt-in, which Voyager
        runs after loading the extension (or after detecting it already loaded).

        Args:
            install: Install the extension first when it is missing. Defaults to
                the ``install_duckpgq`` value passed to the constructor. With
                ``False``, a missing extension raises an actionable error
                instead of downloading anything.

        Raises:
            RuntimeError: If the extension cannot be loaded, naming DuckPGQ and
                the ``INSTALL duckpgq FROM community;`` command.
        """
        if self._duckpgq_loaded:
            return
        if self._duckpgq_is_loaded():
            self._enable_duckpgq_grammar()
            self._duckpgq_loaded = True
            return
        should_install = self._install_duckpgq if install is None else install
        try:
            self.con.execute("LOAD duckpgq;")
        except Exception as load_error:
            if not should_install:
                raise RuntimeError(_duckpgq_error_message(load_error)) from load_error
            if self._read_only:
                raise ReadOnlyViolation(
                    "Cannot install the DuckPGQ extension on a read-only DuckDB bridge",
                    code="READ_ONLY_VIOLATION",
                    context={"engine": "duckdb", "layer": "bridge", "clause": "INSTALL"},
                ) from load_error
            try:
                self.con.execute("INSTALL duckpgq FROM community;")
                self.con.execute("LOAD duckpgq;")
            except Exception as install_error:
                raise RuntimeError(_duckpgq_error_message(install_error)) from install_error
        self._enable_duckpgq_grammar()
        self._duckpgq_loaded = True

    def _ensure_duckpgq_for_statement(
        self, statement: str, analysis: DuckDbStatementInfo | None = None
    ) -> None:
        """Loads DuckPGQ before a statement that needs it."""
        if not self._duckpgq_loaded and (analysis or _analyze_statement(statement)).needs_duckpgq:
            self.ensure_duckpgq()

    def _ensure_duckpgq_on_connection(
        self,
        connection: Any,
        statement: str,
        analysis: DuckDbStatementInfo | None = None,
    ) -> None:
        """Enables DuckPGQ grammar on a child cursor that will run ``statement``.

        DuckDB loads an extension database-wide but keeps
        ``active_grammar_extensions`` per connection, so a child cursor opened
        for streaming needs its own ``LOAD duckpgq`` and ``SET`` before it can
        parse a ``GRAPH_TABLE`` statement.
        """
        if not (analysis or _analyze_statement(statement)).needs_duckpgq:
            return
        self.ensure_duckpgq()
        if connection is self.con:
            return
        connection.execute("LOAD duckpgq;")
        self._enable_duckpgq_grammar(connection)

    def _execute_property_graph_ddl(self, statement: str, connection: Any | None = None) -> Any:
        """Runs DuckPGQ property-graph DDL unprepared, with no parameters argument."""
        target = self.con if connection is None else connection
        _duckdb_complete_pending(target)
        return target.execute(statement)

    def _warn_property_graph_ddl_in_transaction(
        self,
        statement: str,
        analysis: DuckDbStatementInfo | None = None,
        parameters: DuckDbParameters | None = None,
    ) -> None:
        if analysis is None:
            analysis = _maybe_property_graph_ddl_analysis(statement)
            if analysis is None:
                return
        if not analysis.property_graph_ddl or parameters:
            return
        emit_warning(
            "DUCKPGQ_DDL_NOT_TRANSACTIONAL",
            "DuckPGQ property-graph DDL is not transactional: ROLLBACK does not undo CREATE, ALTER or DROP PROPERTY GRAPH; recreate or drop the graph explicitly after a rollback.",
            category=VoyagerTxWarning,
            area="schema",
            stacklevel=None,
        )

    def _format_pgq_statement(
        self,
        statement: str,
        parameters: DuckDbParameters,
        *,
        analysis: DuckDbStatementInfo | None = None,
    ) -> tuple[str, DuckDbParameters]:
        """Interpolates parameters for DuckPGQ GRAPH_TABLE queries where native parameter binding is unsupported."""
        analysis = analysis or _analyze_statement(statement)
        if isinstance(parameters, Mapping):
            validate_pagination_parameters(statement, parameters, dialect=self.dialect)
        if not isinstance(parameters, Mapping):
            # Positional DB-API parameters have no named placeholder to rewrite.
            return statement, parameters
        if not analysis.has_graph_table or not parameters:
            return statement, parameters

        # DuckPGQ's GRAPH_TABLE grammar has no ANY/ALL keyword, so the
        # SQL/PGQ `x = ANY($n)` / `x <> ALL($n)` forms for a list parameter
        # are rewritten to a scalar `IN (...)` tuple. The list is known
        # here, so an empty list becomes FALSE/TRUE like the emitter emits
        # for an empty literal list.
        pieces: list[str] = []
        copied = 0
        for start, end, param_start, param_end, name, kind in analysis.param_spans:
            if name not in parameters:
                continue
            value = parameters[name]
            if kind in ("any", "all") and isinstance(value, (list, tuple)):
                if value:
                    replacement = (
                        f" IN {_encode_duckdb_in_tuple(value, cast_float=True)}"
                        if kind == "any"
                        else f" NOT IN {_encode_duckdb_in_tuple(value, cast_float=True)}"
                    )
                else:
                    # `IN ()` is invalid; FALSE/TRUE is the emitter's empty-list
                    # rendering, kept as a valid comparison of the left operand.
                    replacement = " IN (NULL) AND FALSE" if kind == "any" else " IN (NULL) OR TRUE"
                replace_start = start
                replace_end = end
            else:
                replacement = _encode_duckdb_literal_impl(value, cast_float=True)
                replace_start = param_start
                replace_end = param_end
            pieces.append(statement[copied:replace_start])
            pieces.append(replacement)
            copied = replace_end
        pieces.append(statement[copied:])
        return "".join(pieces), {}

    def _execute_sql_relation(
        self, stmt: str, params: dict[str, Any] | list[Any]
    ) -> tuple[Any, Sequence[Any]] | None:
        """Runs ``stmt`` once via ``con.sql`` when supported, returning ``(relation, description)``."""
        sql_fn = getattr(self.con, "sql", None)
        if not callable(sql_fn):
            return None
        _duckdb_complete_pending(self.con)
        relation = sql_fn(stmt, params=params or None)
        if relation is None:
            return None, ()
        return relation, _duckdb_relation_description(relation)

    def _execute_dbapi(self, stmt: str, params: dict[str, Any] | list[Any]) -> Any:
        """Runs ``stmt`` exactly once through the eager DB-API ``execute()`` path."""
        _duckdb_complete_pending(self.con)
        return self.con.execute(stmt, params)

    def _relation_arrow_table(self, relation: Any, description: Sequence[Any]) -> Any | None:
        """Materializes ``relation`` as Arrow once, projecting any ``TIMETZ`` values to text."""
        projection = _duckdb_timetz_projection(description)
        if projection is not None:
            return self._arrow_table(relation.project(projection))
        return self._arrow_table(relation)

    def execute(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        *,
        _in_transaction: bool = False,
    ) -> list[dict[str, Any]]:
        """Executes query on DuckDB.

        Preserves exact calendar ``months``, ``days``, ``seconds``, and
        ``nanoseconds`` on ``INTERVAL`` values (top-level or nested in
        ``LIST``/``ARRAY``/``STRUCT``/``MAP``/``UNION``) and retains ``TIMETZ``
        UTC offsets by projecting ``TIMETZ`` to ISO text before reading Arrow
        ``month_day_nano_interval``. Queries without any ``INTERVAL`` value
        decode via ``fetchall()``. ``TIMETZ`` values representable by Python's
        ``datetime.time`` decode as timezone-aware ``datetime.time`` objects,
        while valid database values Python cannot hold (such as ``24:00:00``)
        remain normalized ISO text strings (e.g. ``'24:00:00+00:00'``).

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            List of record dictionaries.
        """
        self._enforce_read_only(statement)
        analysis = _analyze_statement(statement)
        self._ensure_duckpgq_for_statement(statement, analysis)
        stmt, params = self._format_pgq_statement(statement, parameters or {}, analysis=analysis)
        self._enforce_read_only(stmt)
        params = _adapt_duckdb_parameters(stmt, params)
        if analysis.property_graph_ddl and not params:
            if _in_transaction:
                self._warn_property_graph_ddl_in_transaction(stmt, analysis)
            rel = self._execute_property_graph_ddl(stmt)
            ddl_description = tuple(rel.description) if rel.description else ()
            if not ddl_description:
                return BridgeResult([], columns=())
            if _duckdb_description_has_interval(
                ddl_description
            ) or _duckdb_description_has_union_json(ddl_description):
                arrow_table = self._arrow_table(rel)
                if arrow_table is not None:
                    return _records_from_duckdb_arrow(ddl_description, arrow_table)
            return _records_from_duckdb_rows(ddl_description, rel.fetchall())
        if _statement_needs_relation(stmt, analysis):
            sql_res = self._execute_sql_relation(stmt, params)
            if sql_res is not None:
                relation, description = sql_res
                if relation is None or not description:
                    return BridgeResult([], columns=())
                if _duckdb_description_has_interval(
                    description
                ) or _duckdb_description_has_union_json(description):
                    arrow_table = self._relation_arrow_table(relation, description)
                    if arrow_table is not None:
                        return _records_from_duckdb_arrow(description, arrow_table)
                return _records_from_duckdb_rows(description, relation.fetchall())

        # Eager DB-API fast path for simple reads and non-RETURNING DML. The
        # statement is executed exactly once: results are decoded from this
        # cursor, never re-run through ``con.sql()``.
        rel = self._execute_dbapi(stmt, params)
        if not rel.description:
            return BridgeResult([], columns=())
        description = tuple(rel.description)
        has_interval = _duckdb_description_has_interval(
            description
        ) or _duckdb_description_has_union_json(description)
        has_timetz = _duckdb_description_has_timetz(description)
        if has_interval and not has_timetz:
            arrow_table = self._arrow_table(rel)
            if arrow_table is not None:
                return _records_from_duckdb_arrow(description, arrow_table)
        if has_interval and has_timetz and _is_replayable_read(stmt, analysis):
            # The DB-API cursor folds calendar months into 30-day timedeltas and
            # Arrow drops TIMETZ offsets, so only the projecting relation can keep
            # both. This is a side-effect-free read; no DML is ever replayed.
            sql_res = self._execute_sql_relation(stmt, params)
            if sql_res is not None:
                relation, relation_description = sql_res
                if relation is not None and relation_description:
                    arrow_table = self._relation_arrow_table(relation, relation_description)
                    if arrow_table is not None:
                        return _records_from_duckdb_arrow(relation_description, arrow_table)
        return _records_from_duckdb_rows(description, rel.fetchall())

    def _open_arrow_stream(
        self,
        connection: Any,
        stmt: str,
        params: dict[str, Any] | list[Any],
        fetch_size: int,
        *,
        cursor: Any = None,
        on_close: Callable[[], None] | None = None,
    ) -> Any:
        """Opens ``relation.to_arrow_reader(batch_size)`` on ``connection``."""
        relation = connection.sql(stmt, params=params or None)
        if relation is None:
            if cursor is not None:
                cursor.close()
            return BufferedBridgeStream.from_records([], fetch_size)
        description = _duckdb_relation_description(relation)
        if not description:
            if cursor is not None:
                cursor.close()
            return BufferedBridgeStream.from_records([], fetch_size)
        projection = _duckdb_timetz_projection(description)
        if projection is not None:
            relation = relation.project(projection)
        reader = relation.to_arrow_reader(batch_size=fetch_size)
        return DuckDbArrowStream(reader, description, cursor=cursor, on_close=on_close)

    def stream(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        """Opens a DuckDB Arrow record batch stream over an isolated child cursor.

        A child cursor owns its own active result slot, so other queries may run
        on the main connection while the stream is open. Batches contain exactly
        ``fetch_size`` rows (except the last) and are canonicalized per batch
        exactly like :meth:`execute_to_arrow`.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per Arrow record batch.

        Returns:
            A DuckDB Arrow batch stream or an empty buffered stream.
        """
        self._enforce_read_only(statement)
        analysis = _analyze_statement(statement)
        self._ensure_duckpgq_for_statement(statement, analysis)
        stmt, params = self._format_pgq_statement(statement, parameters or {}, analysis=analysis)
        self._enforce_read_only(stmt)
        params = _adapt_duckdb_parameters(stmt, params)
        fetch_size = max(1, int(fetch_size))
        stream_con = self.con.cursor()
        try:
            self._ensure_duckpgq_on_connection(stream_con, stmt, analysis)
            if analysis.property_graph_ddl and not params:
                result = self._execute_property_graph_ddl(stmt, stream_con)
                description = tuple(result.description) if result.description else ()
                if not description:
                    stream_con.close()
                    return BufferedBridgeStream.from_records([], fetch_size)
                with warnings.catch_warnings():
                    warnings.filterwarnings("ignore", message="Arrow output on a DB-API result.*")
                    reader = result.to_arrow_reader(batch_size=fetch_size)
                return DuckDbArrowStream(reader, description, cursor=stream_con)
            return self._open_arrow_stream(stream_con, stmt, params, fetch_size, cursor=stream_con)
        except BaseException:
            stream_con.close()
            raise

    def execute_to_arrow(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        *,
        _in_transaction: bool = False,
    ) -> Any:
        """Executes a query and returns an Arrow table with Voyager's export types.

        ``UUID`` columns use ``fixed_size_binary(16)`` (``arrow.uuid`` storage),
        ``JSON`` columns are UTF-8 JSON text tagged ``voyager.encoding=json``,
        ``TIMETZ`` columns (and nested ``TIMETZ`` values) are ISO text tagged
        ``voyager.type=time_tz`` because Arrow has no timezone-aware time type,
        and ``HUGEINT`` columns stay ``decimal128(38, 0)`` tagged
        ``voyager.type=hugeint`` because Arrow has no portable int128 type.

        Statements run once through ``con.sql`` (including single queries, DML
        ``RETURNING``, and multi-statement SQL), projecting any top-level or
        nested ``TIMETZ`` to ISO text before one Arrow materialization so
        calendar ``INTERVAL`` months are preserved everywhere. Connections without
        ``sql()`` fall back to the single-execution DB-API path.
        """
        import pyarrow as pa

        self._enforce_read_only(statement)
        analysis = _analyze_statement(statement)
        self._ensure_duckpgq_for_statement(statement, analysis)
        stmt, params = self._format_pgq_statement(statement, parameters or {}, analysis=analysis)
        self._enforce_read_only(stmt)
        params = _adapt_duckdb_parameters(stmt, params)
        if analysis.property_graph_ddl and not params:
            if _in_transaction:
                self._warn_property_graph_ddl_in_transaction(stmt, analysis)
            rel = self._execute_property_graph_ddl(stmt)
            if not rel.description:
                return pa.Table.from_pylist([])
            ddl_description = tuple(rel.description)
            if _duckdb_description_has_timetz(ddl_description):
                return _duckdb_rows_to_arrow(ddl_description, rel.fetchall())
            arrow_table = self._arrow_table(rel)
            if arrow_table is None:
                return _duckdb_rows_to_arrow(ddl_description, rel.fetchall())
            return _duckdb_arrow_table_to_canonical(arrow_table, ddl_description)
        sql_res = self._execute_sql_relation(stmt, params)
        if sql_res is not None:
            relation, description = sql_res
            if relation is None or not description:
                return pa.Table.from_pylist([])
            arrow_table = self._relation_arrow_table(relation, description)
            if arrow_table is None:
                return _duckdb_rows_to_arrow(description, relation.fetchall())
            return _duckdb_arrow_table_to_canonical(arrow_table, description)

        rel = self._execute_dbapi(stmt, params)
        if not rel.description:
            return pa.Table.from_pylist([])
        description = tuple(rel.description)
        if _duckdb_description_has_timetz(description):
            return _duckdb_rows_to_arrow(description, rel.fetchall())
        arrow_table = self._arrow_table(rel)
        if arrow_table is None:
            return _duckdb_rows_to_arrow(description, rel.fetchall())
        return _duckdb_arrow_table_to_canonical(arrow_table, description)

    def execute_to_polars(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        *,
        _in_transaction: bool = False,
    ) -> pl.DataFrame:
        """Executes query and streams to Polars DataFrame from the Arrow result.

        Statements run once through ``con.sql``; top-level or nested ``TIMETZ``
        values are projected to ISO text on that relation so calendar ``INTERVAL``
        months still stream from Arrow instead of DB-API rows.

        ``UUID`` columns are ``Binary`` (16 bytes), ``TIMETZ`` and ``JSON``
        columns are UTF-8 text (Polars strips Arrow field metadata), and
        ``HUGEINT`` columns are ``pl.Decimal`` because Polars' ``Int128`` cannot
        be exported back to Arrow.

        DuckDB ``UNION`` columns, top-level or nested, are exported as a
        ``Struct`` with one field per union member plus a ``tag`` string field
        naming the active member (the tag field is suffixed only if a member is
        already called ``tag``). Polars has no union data type and cannot import
        an Arrow union, so this conversion happens before ``pl.from_arrow()``.
        A struct preserves each member's Arrow type and any nested structure;
        tagged JSON text would lose both. A ``UserWarning`` names each converted
        column.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            Polars DataFrame.
        """
        self._enforce_read_only(statement)
        analysis = _analyze_statement(statement)
        self._ensure_duckpgq_for_statement(statement, analysis)
        stmt, params = self._format_pgq_statement(statement, parameters or {}, analysis=analysis)
        self._enforce_read_only(stmt)
        params = _adapt_duckdb_parameters(stmt, params)
        if analysis.property_graph_ddl and not params:
            if _in_transaction:
                self._warn_property_graph_ddl_in_transaction(stmt, analysis)
            rel = self._execute_property_graph_ddl(stmt)
            if not rel.description:
                return pl.DataFrame()
            ddl_description = tuple(rel.description)
            if _duckdb_description_has_timetz(ddl_description):
                return arrow_table_to_polars(_duckdb_rows_to_arrow(ddl_description, rel.fetchall()))
            arrow_table = self._arrow_table(rel)
            if arrow_table is not None:
                arrow_table = _duckdb_arrow_table_to_canonical(arrow_table, ddl_description)
                return arrow_table_to_polars(arrow_table)
            return records_to_polars(_records_from_duckdb_rows(ddl_description, rel.fetchall()))
        sql_res = self._execute_sql_relation(stmt, params)
        if sql_res is not None:
            relation, description = sql_res
            if relation is None or not description:
                return pl.DataFrame()
            arrow_table = self._relation_arrow_table(relation, description)
            if arrow_table is None:
                return arrow_table_to_polars(
                    _duckdb_rows_to_arrow(description, relation.fetchall())
                )
            return arrow_table_to_polars(_duckdb_arrow_table_to_canonical(arrow_table, description))

        rel = self._execute_dbapi(stmt, params)
        if not rel.description:
            return pl.DataFrame()
        description = tuple(rel.description)
        if _duckdb_description_has_timetz(description):
            return arrow_table_to_polars(_duckdb_rows_to_arrow(description, rel.fetchall()))
        arrow_table = self._arrow_table(rel)
        if arrow_table is not None:
            arrow_table = _duckdb_arrow_table_to_canonical(arrow_table, description)
            return arrow_table_to_polars(arrow_table)
        return records_to_polars(_records_from_duckdb_rows(description, rel.fetchall()))

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
        *,
        _in_transaction: bool = False,
    ) -> BulkExecutionResult:
        """Executes bulk ingestion plan in DuckDB.

        Args:
            plan_or_statement: BulkIngestionPlan or statement.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult metrics.
        """
        if self.read_only:
            raise _bulk_read_only_error()
        start_time = time.perf_counter()
        statement = ""
        total_records = 0
        total_batches = 0

        self._fallback_primary_key = None
        if isinstance(plan_or_statement, str):
            statement = plan_or_statement
            batch_list = batches or []
            total_batches = len(batch_list)
            for b in batch_list:
                batch_data = b.get("batch", [])
                total_records += len(batch_data)
                if _CYPHER_BULK_STATEMENT_PATTERN.match(statement):
                    # A failed statement aborts the whole explicit transaction on
                    # DuckDB 2.0, so never send the Cypher plan to the parser.
                    self._fallback_bulk_ingest(statement, batch_data)
                    continue
                try:
                    analysis = _maybe_property_graph_ddl_analysis(statement)
                    if analysis is not None and not b:
                        self._ensure_duckpgq_for_statement(statement, analysis)
                        if _in_transaction:
                            self._warn_property_graph_ddl_in_transaction(statement, analysis)
                        self._execute_property_graph_ddl(statement)
                        continue
                    self.con.execute(statement, b)
                except Exception:
                    self._fallback_bulk_ingest(statement, batch_data)
        else:
            statement = plan_or_statement.statement
            column_types = getattr(plan_or_statement, "column_types", None)
            self._fallback_primary_key = getattr(plan_or_statement, "_duckdb_primary_key", None)
            for batch_item in plan_or_statement:
                total_batches += 1
                batch_data = batch_item.parameters.get("batch", [])
                total_records += len(batch_data)
                if _CYPHER_BULK_STATEMENT_PATTERN.match(batch_item.statement):
                    self._fallback_bulk_ingest(batch_item.statement, batch_data, column_types)
                    continue
                try:
                    analysis = _maybe_property_graph_ddl_analysis(batch_item.statement)
                    if analysis is not None and not batch_item.parameters:
                        self._ensure_duckpgq_for_statement(batch_item.statement, analysis)
                        if _in_transaction:
                            self._warn_property_graph_ddl_in_transaction(
                                batch_item.statement, analysis
                            )
                        self._execute_property_graph_ddl(batch_item.statement)
                        continue
                    self.con.execute(batch_item.statement, batch_item.parameters)
                except Exception:
                    self._fallback_bulk_ingest(batch_item.statement, batch_data, column_types)

        return BulkExecutionResult(
            total_batches=total_batches,
            total_records=total_records,
            duration_seconds=time.perf_counter() - start_time,
            statement=statement,
        )

    def _fallback_bulk_ingest(
        self,
        statement: str,
        batch_data: list[dict[str, Any]],
        column_types: dict[str, str] | None = None,
    ) -> None:
        """Fallback for relational graph tables in DuckDB when raw Cypher UNWIND is executed.

        Table and column identifiers are double-quoted through the shared
        DuckDB identifier helper. When ``column_types`` declares the model
        schema, a record key absent from that schema raises
        ``VoyagerInputValueError`` before any table is created or changed.
        """
        if not batch_data:
            return
        import pyarrow as pa

        if column_types:
            declared_keys = set(column_types)
            for record in batch_data:
                unknown = [key for key in record if key not in declared_keys]
                if unknown:
                    raise VoyagerInputValueError(
                        f"Bulk input row contains key(s) not declared on the model: {unknown!r}",
                        code="INVALID_INPUT",
                        context={"engine": "duckdb", "layer": "bridge"},
                    )

        primary_key = getattr(self, "_fallback_primary_key", None)

        relationship = _BULK_RELATIONSHIP_PATTERN.search(statement)
        if relationship is not None:
            self._fallback_bulk_ingest_relationships(statement, relationship.group(1), batch_data)
            return

        table_name = _bulk_node_label(statement) or "entities"
        tbl = pa.Table.from_pylist(batch_data)
        self.con.register("_voyager_temp_batch", tbl)
        is_merge = bool(_BULK_MERGE_PATTERN.search(statement))
        merge_key_cols, on_match_cols = _bulk_merge_properties(statement) if is_merge else ([], [])
        if merge_key_cols:
            pk_cols = merge_key_cols
        elif primary_key:
            pk_cols = [primary_key]
        elif "id" in tbl.column_names:
            pk_cols = ["id"]
        else:
            pk_cols = []
        batch_cols = set(tbl.column_names)
        table_pk_cols = [col for col in pk_cols if col in batch_cols]
        declared = column_types or {}
        table_ident = _duckdb_quote_identifier(table_name)
        try:
            tables = [r[0] for r in self.con.execute("SHOW TABLES").fetchall()]
            if table_name not in tables:
                # Use the model's declared field types so integers, floats and
                # booleans stay comparable in SQL; undeclared columns stay text.
                col_defs = []
                for col in tbl.column_names:
                    col_type = declared.get(col, "VARCHAR")
                    col_ident = _duckdb_quote_identifier(col)
                    if len(table_pk_cols) == 1 and col == table_pk_cols[0]:
                        col_defs.append(f"{col_ident} {col_type} PRIMARY KEY")
                    else:
                        col_defs.append(f"{col_ident} {col_type}")
                if len(table_pk_cols) > 1:
                    pk_list = ", ".join(_duckdb_quote_identifier(col) for col in table_pk_cols)
                    col_defs.append(f"PRIMARY KEY ({pk_list})")
                self.con.execute(
                    f"CREATE TABLE IF NOT EXISTS {table_ident} ({', '.join(col_defs)})"
                )
            else:
                existing_cols = {
                    str(row[0]).lower()
                    for row in self.con.execute(f"DESCRIBE {table_ident}").fetchall()
                }
                for col in tbl.column_names:
                    if col.lower() not in existing_cols:
                        col_type = declared.get(col, "VARCHAR")
                        col_ident = _duckdb_quote_identifier(col)
                        self.con.execute(
                            f"ALTER TABLE {table_ident} ADD COLUMN {col_ident} {col_type}"
                        )
                        existing_cols.add(col.lower())

            if is_merge and merge_key_cols:
                update_cols = [col for col in on_match_cols if col in batch_cols]
                conflict_target = ", ".join(_duckdb_quote_identifier(col) for col in merge_key_cols)
                if update_cols:
                    set_clause = ", ".join(
                        f"{_duckdb_quote_identifier(col)} = EXCLUDED.{_duckdb_quote_identifier(col)}"
                        for col in update_cols
                    )
                    self.con.execute(
                        f"INSERT INTO {table_ident} BY NAME SELECT * FROM _voyager_temp_batch "
                        f"ON CONFLICT ({conflict_target}) DO UPDATE SET {set_clause}"
                    )
                else:
                    self.con.execute(
                        f"INSERT INTO {table_ident} BY NAME SELECT * FROM _voyager_temp_batch "
                        f"ON CONFLICT ({conflict_target}) DO NOTHING"
                    )
            elif table_pk_cols:
                self.con.execute(
                    f"INSERT OR REPLACE INTO {table_ident} BY NAME SELECT * FROM _voyager_temp_batch"
                )
            else:
                self.con.execute(
                    f"INSERT INTO {table_ident} BY NAME SELECT * FROM _voyager_temp_batch"
                )
        finally:
            self.con.unregister("_voyager_temp_batch")

    def _fallback_bulk_ingest_relationships(
        self, statement: str, rel_type: str, batch_data: list[dict[str, Any]]
    ) -> None:
        """Inserts a relationship bulk batch into the generated SQL/PGQ edge table.

        ``SchemaManager.generate_table_ddl(..., dialect="duckdb")`` emits the
        edge table as ``<type_name>`` with a surrogate ``id``, endpoint columns
        ``src_<primary key>`` / ``dst_<primary key>``, and the relationship
        properties. The openCypher bulk plan carries the endpoints as
        ``from_<key>`` / ``to_<key>``, so rename them and insert the columns the
        edge table actually has. A missing edge table is created from the batch.
        """
        import pyarrow as pa

        from_match = _BULK_FROM_PATTERN.search(statement)
        to_match = _BULK_TO_PATTERN.search(statement)
        from_key = from_match.group(1) if from_match else "id"
        to_key = to_match.group(1) if to_match else "id"
        src_column = f"src_{from_key}"
        dst_column = f"dst_{to_key}"

        rows: list[dict[str, Any]] = []
        for record in batch_data:
            row = dict(record)
            if f"from_{from_key}" in row:
                row[src_column] = row.pop(f"from_{from_key}")
            if f"to_{to_key}" in row:
                row[dst_column] = row.pop(f"to_{to_key}")
            rows.append(row)

        table_name = rel_type.lower()
        table = _duckdb_quote_identifier(table_name)
        tbl = pa.Table.from_pylist(rows)
        self.con.register("_voyager_temp_batch", tbl)
        try:
            tables = [r[0] for r in self.con.execute("SHOW TABLES").fetchall()]
            if table_name not in tables:
                self.con.execute(f"CREATE TABLE {table} AS SELECT * FROM _voyager_temp_batch")
                return

            table_columns = {
                str(row[0]) for row in self.con.execute(f"DESCRIBE {table}").fetchall()
            }
            insert_columns = [column for column in tbl.column_names if column in table_columns]
            missing = [column for column in (src_column, dst_column) if column not in table_columns]
            if missing:
                raise RuntimeError(
                    f"DuckDB edge table {table} has no endpoint column(s) {missing}; "
                    'expected the layout from generate_table_ddl(..., dialect="duckdb")'
                )
            quoted = ", ".join(_duckdb_quote_identifier(column) for column in insert_columns)
            self.con.execute(
                f"INSERT INTO {table} ({quoted}) SELECT {quoted} FROM _voyager_temp_batch"
            )
        finally:
            self.con.unregister("_voyager_temp_batch")

    def ping(self) -> bool:
        """Pings DuckDB to verify connection liveness."""
        try:
            self.con.execute("SELECT 1")
            return True
        except Exception:
            return False

    def server_info(self) -> ServerInfo:
        """Returns DuckDB engine metadata."""
        import duckdb

        return ServerInfo(
            product="DuckDB",
            version=getattr(duckdb, "__version__", None),
            protocol_version=None,
            agent=None,
        )

    def begin_transaction(self) -> DuckDbBridgeTransaction:
        """Begins an explicit DuckDB transaction on the bridge connection."""
        return DuckDbBridgeTransaction(self)

    def close(self) -> None:
        """Closes connection."""
        if hasattr(self.con, "close"):
            self.con.close()


class DuckDbBridgeTransaction:
    """Explicit DuckDB / DuckPGQ transaction holding one connection.

    DuckDB has no savepoints and no nested transactions: ``BEGIN`` inside an
    existing transaction fails. A failing statement aborts the whole DuckDB
    transaction, so this wrapper marks the transaction ``FAILED`` and rejects
    further statements until it is rolled back.
    """

    _savepoint_error_message = (
        "DuckDB transactions do not support savepoints; "
        "use Apache AGE/PostgreSQL for real savepoints"
    )

    def __init__(self, bridge: DuckDbBridge) -> None:
        """Starts an explicit transaction on the bridge's connection.

        Args:
            bridge: Parent DuckDB bridge.

        Raises:
            RuntimeError: If the connection is already inside a transaction.
        """
        self._bridge = bridge
        try:
            bridge.con.execute("BEGIN")
        except Exception as exc:
            raise _transaction_error(
                "cannot begin a DuckDB transaction: the connection may already be inside "
                f"a transaction (DuckDB has no nested transactions): {exc}",
                engine="duckdb",
            ) from exc
        self._state = "ACTIVE"
        self._open_stream = False
        self._active_stream: Any = None

    @property
    def state(self) -> str:
        """Returns the lifecycle state ('ACTIVE', 'FAILED', 'COMMITTED', 'ROLLED_BACK')."""
        return self._state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction accepts statements."""
        return self._state == "ACTIVE"

    @property
    def supports_savepoints(self) -> bool:
        """DuckDB has no savepoints."""
        return False

    def _mark_failed(self) -> None:
        """Marks the transaction aborted after a statement/driver error."""
        self._state = "FAILED"

    def _ensure_executable(self) -> None:
        """Rejects further statements once the transaction has failed."""
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back before executing more statements",
                engine="duckdb",
            )
        if not self.is_active:
            raise _transaction_error(
                "Cannot execute query on inactive transaction", engine="duckdb"
            )

    def _ensure_no_open_stream(self) -> None:
        """Fails fast when a stream is open on this transaction's connection."""
        if self._open_stream:
            raise _transaction_error(
                "an active stream is open on this transaction; close or exhaust it first",
                engine="duckdb",
            )

    def _clear_open_stream(self) -> None:
        """Clears the open-stream fail-fast flag."""
        self._open_stream = False
        self._active_stream = None

    def stream(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        """Opens a DuckDB Arrow stream on this transaction's own connection.

        Running on ``self._bridge.con`` (not a child cursor) makes the stream
        observe uncommitted writes from earlier statements in the transaction.
        While it is open, other statements and ``commit()`` fail fast.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per Arrow record batch.

        Returns:
            A DuckDB Arrow batch stream or an empty buffered stream.
        """
        self._ensure_executable()
        self._ensure_no_open_stream()
        bridge = self._bridge
        try:
            bridge._enforce_read_only(statement)
            analysis = _analyze_statement(statement)
            bridge._ensure_duckpgq_for_statement(statement, analysis)
            stmt, params = bridge._format_pgq_statement(
                statement, parameters or {}, analysis=analysis
            )
            bridge._enforce_read_only(stmt)
            params = _adapt_duckdb_parameters(stmt, params)
            fetch_size = max(1, int(fetch_size))
            stream: BufferedBridgeStream | DuckDbArrowStream
            if analysis.property_graph_ddl and not params:
                bridge._warn_property_graph_ddl_in_transaction(statement, analysis)
                result = bridge._execute_property_graph_ddl(stmt, bridge.con)
                description = tuple(result.description) if result.description else ()
                if not description:
                    stream = BufferedBridgeStream.from_records(
                        [], fetch_size, close_callback=self._clear_open_stream
                    )
                else:
                    with warnings.catch_warnings():
                        warnings.filterwarnings(
                            "ignore", message="Arrow output on a DB-API result.*"
                        )
                        reader = result.to_arrow_reader(batch_size=fetch_size)
                    stream = DuckDbArrowStream(
                        reader, description, on_close=self._clear_open_stream
                    )
            else:
                stream = bridge._open_arrow_stream(
                    bridge.con, stmt, params, fetch_size, on_close=self._clear_open_stream
                )
        except BaseException:
            self._mark_failed()
            raise
        self._open_stream = True
        self._active_stream = stream
        return stream

    def execute(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> list[dict[str, Any]]:
        """Executes a statement inside the transaction through the DuckPGQ bridge."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        try:
            return self._bridge.execute(statement, parameters, _in_transaction=True)
        except BaseException:
            self._mark_failed()
            raise

    def execute_to_polars(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> pl.DataFrame:
        """Executes a statement through the DuckPGQ bridge and returns Polars."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        try:
            return self._bridge.execute_to_polars(statement, parameters, _in_transaction=True)
        except BaseException:
            self._mark_failed()
            raise

    def execute_to_arrow(self, statement: str, parameters: DuckDbParameters | None = None) -> Any:
        """Executes a statement through the DuckPGQ bridge and returns Arrow."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        try:
            return self._bridge.execute_to_arrow(statement, parameters, _in_transaction=True)
        except BaseException:
            self._mark_failed()
            raise

    def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk plan inside the transaction."""
        self._ensure_executable()
        self._ensure_no_open_stream()
        try:
            return self._bridge.execute_bulk(plan_or_statement, batches, _in_transaction=True)
        except BaseException:
            self._mark_failed()
            raise

    def commit(self) -> None:
        """Commits the transaction."""
        self._ensure_no_open_stream()
        if self._state == "FAILED":
            raise _transaction_error(
                "transaction is aborted; roll back instead of committing",
                engine="duckdb",
            )
        if not self.is_active:
            raise _transaction_error("Cannot commit inactive transaction", engine="duckdb")
        try:
            self._bridge.con.execute("COMMIT")
            self._state = "COMMITTED"
        except BaseException:
            self._mark_failed()
            raise

    def rollback(self) -> None:
        """Rolls the transaction back, closing any open stream first."""
        if self._state not in ("ACTIVE", "FAILED"):
            raise _transaction_error("Cannot rollback inactive transaction", engine="duckdb")
        stream = self._active_stream
        self._active_stream = None
        if stream is not None:
            try:
                stream.close()
            except Exception:
                pass
        self._open_stream = False
        try:
            self._bridge.con.execute("ROLLBACK")
            self._state = "ROLLED_BACK"
        except BaseException:
            self._mark_failed()
            raise

    def savepoint(self, name: str) -> None:
        """Raises because DuckDB does not support savepoints."""
        raise _transaction_error(self._savepoint_error_message, engine="duckdb")

    def rollback_to_savepoint(self, name: str) -> None:
        """Raises because DuckDB does not support savepoints."""
        raise _transaction_error(self._savepoint_error_message, engine="duckdb")

    def release_savepoint(self, name: str) -> None:
        """Raises because DuckDB does not support savepoints."""
        raise _transaction_error(self._savepoint_error_message, engine="duckdb")


class AsyncDuckDbBridge:
    """Asynchronous DuckDB driver bridge using asyncio worker threads."""

    def __init__(
        self,
        connection: Any,
        graph_name: str | None = None,
        *,
        install_duckpgq: bool = False,
    ) -> None:
        """Initializes AsyncDuckDbBridge.

        Args:
            connection: DuckDB connection object.
            graph_name: Optional DuckPGQ property graph name to target.
            install_duckpgq: Install the DuckPGQ extension when it is not already
                available before loading it. Off by default because installing
                downloads the extension from the DuckDB extension repository.
        """
        if graph_name is not None:
            validate_graph_name(graph_name, dialect="duck_pgq")
        self.sync_bridge = DuckDbBridge(
            connection, graph_name=graph_name, install_duckpgq=install_duckpgq
        )

    @property
    def graph_name(self) -> str | None:
        """Configured DuckPGQ property graph name, or None."""
        return self.sync_bridge.graph_name

    @graph_name.setter
    def graph_name(self, value: str | None) -> None:
        self.sync_bridge.graph_name = value

    @property
    def read_only(self) -> bool:
        """Whether the wrapped DuckDB connection was opened read-only."""
        return self.sync_bridge.read_only

    @read_only.setter
    def read_only(self, value: bool) -> None:
        self.sync_bridge.read_only = bool(value)

    @property
    def dialect(self) -> str:
        """Default query dialect for this bridge."""
        return self.sync_bridge.dialect

    def set_install_duckpgq(self, install: bool) -> None:
        """Sets the DuckPGQ install opt-in; see `DuckDbBridge.set_install_duckpgq`."""
        self.sync_bridge.set_install_duckpgq(install)

    def ensure_duckpgq(self, install: bool | None = None) -> None:
        """Loads DuckPGQ on the wrapped connection once; see `DuckDbBridge.ensure_duckpgq`."""
        self.sync_bridge.ensure_duckpgq(install)

    async def execute(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> list[dict[str, Any]]:
        """Asynchronously executes query.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            List of record dictionaries.
        """
        return await asyncio.to_thread(self.sync_bridge.execute, statement, parameters)

    async def stream(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        fetch_size: int = 1_000,
    ) -> SyncBridgeStreamAsAsync:
        """Opens a DuckDB Arrow record batch stream off the event loop.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per Arrow record batch.

        Returns:
            An async wrapper over the DuckDB Arrow batch stream.
        """
        stream = await asyncio.to_thread(self.sync_bridge.stream, statement, parameters, fetch_size)
        return SyncBridgeStreamAsAsync(stream, offload=True)

    @_mark_coroutine_function
    def execute_to_polars(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> Coroutine[Any, Any, pl.DataFrame]:
        """Asynchronously streams query results to Polars DataFrame.

        Args:
            statement: Query statement.
            parameters: Query parameters.

        Returns:
            Polars DataFrame.
        """
        caller = capture_caller_location()

        async def _run() -> pl.DataFrame:
            pending_warnings: list[tuple[Any, ...]] = []
            try:
                with defer_warnings_for_async() as pending_warnings:
                    return await asyncio.to_thread(
                        self.sync_bridge.execute_to_polars, statement, parameters
                    )
            finally:
                flush_deferred_warnings(pending_warnings, caller=caller)

        return _run()

    async def execute_to_arrow(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> Any:
        """Asynchronously streams query results to an Arrow table."""
        return await asyncio.to_thread(self.sync_bridge.execute_to_arrow, statement, parameters)

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Asynchronously executes bulk ingestion plan.

        Args:
            plan_or_statement: BulkIngestionPlan or statement.
            batches: Batch parameter sequence.

        Returns:
            BulkExecutionResult.
        """
        return await asyncio.to_thread(self.sync_bridge.execute_bulk, plan_or_statement, batches)

    async def ping(self) -> bool:
        """Pings DuckDB asynchronously to verify connection liveness."""
        return await asyncio.to_thread(self.sync_bridge.ping)

    async def server_info(self) -> ServerInfo:
        """Asynchronously returns DuckDB engine metadata."""
        return self.sync_bridge.server_info()

    async def begin_transaction(self) -> AsyncDuckDbBridgeTransaction:
        """Begins an explicit DuckDB transaction asynchronously."""
        sync_tx = await asyncio.to_thread(self.sync_bridge.begin_transaction)
        return AsyncDuckDbBridgeTransaction(sync_tx)

    async def close(self) -> None:
        """Closes connection asynchronously."""
        await asyncio.to_thread(self.sync_bridge.close)


class AsyncDuckDbBridgeTransaction:
    """Asynchronous wrapper around a synchronous DuckDB transaction."""

    def __init__(self, transaction: DuckDbBridgeTransaction) -> None:
        """Initializes the async transaction wrapper."""
        self._sync = transaction

    @property
    def state(self) -> str:
        """Returns the lifecycle state."""
        return self._sync.state

    @property
    def is_active(self) -> bool:
        """Returns whether the transaction accepts statements."""
        return self._sync.is_active

    @property
    def supports_savepoints(self) -> bool:
        """DuckDB has no savepoints."""
        return False

    async def stream(
        self,
        statement: str,
        parameters: DuckDbParameters | None = None,
        fetch_size: int = 1_000,
    ) -> SyncBridgeStreamAsAsync:
        """Opens an Arrow stream on the transaction's own connection.

        Args:
            statement: Query statement.
            parameters: Query parameters.
            fetch_size: Maximum rows per Arrow record batch.

        Returns:
            An async wrapper over the transaction's DuckDB Arrow batch stream.
        """
        try:
            stream = await asyncio.to_thread(self._sync.stream, statement, parameters, fetch_size)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise
        return SyncBridgeStreamAsAsync(stream, offload=True)

    async def execute(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> list[dict[str, Any]]:
        """Executes a statement inside the transaction."""
        try:
            return await asyncio.to_thread(self._sync.execute, statement, parameters)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    @_mark_coroutine_function
    def execute_to_polars(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> Coroutine[Any, Any, pl.DataFrame]:
        """Executes a statement and returns a Polars DataFrame."""
        caller = capture_caller_location()

        async def _run() -> pl.DataFrame:
            pending_warnings: list[tuple[Any, ...]] = []
            try:
                with defer_warnings_for_async() as pending_warnings:
                    return await asyncio.to_thread(
                        self._sync.execute_to_polars, statement, parameters
                    )
            except asyncio.CancelledError:
                self._sync._mark_failed()
                raise
            finally:
                flush_deferred_warnings(pending_warnings, caller=caller)

        return _run()

    async def execute_to_arrow(
        self, statement: str, parameters: DuckDbParameters | None = None
    ) -> Any:
        """Executes a statement and returns an Arrow table."""
        try:
            return await asyncio.to_thread(self._sync.execute_to_arrow, statement, parameters)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def execute_bulk(
        self,
        plan_or_statement: BulkIngestionPlan | str,
        batches: Sequence[dict[str, Any]] | None = None,
    ) -> BulkExecutionResult:
        """Executes a bulk plan inside the transaction."""
        try:
            return await asyncio.to_thread(self._sync.execute_bulk, plan_or_statement, batches)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def commit(self) -> None:
        """Commits the transaction."""
        try:
            await asyncio.to_thread(self._sync.commit)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def rollback(self) -> None:
        """Rolls the transaction back."""
        try:
            await asyncio.to_thread(self._sync.rollback)
        except asyncio.CancelledError:
            self._sync._mark_failed()
            raise

    async def savepoint(self, name: str) -> None:
        """Raises because DuckDB does not support savepoints."""
        raise _transaction_error(self._sync._savepoint_error_message, engine="duckdb")

    async def rollback_to_savepoint(self, name: str) -> None:
        """Raises because DuckDB does not support savepoints."""
        raise _transaction_error(self._sync._savepoint_error_message, engine="duckdb")

    async def release_savepoint(self, name: str) -> None:
        """Raises because DuckDB does not support savepoints."""
        raise _transaction_error(self._sync._savepoint_error_message, engine="duckdb")


def _duckdb_hashable_map_key(decoded_key: Any, raw_key: Any) -> Any:
    """Returns ``decoded_key`` when hashable as a Python dict key, else ``raw_key``."""
    try:
        hash(decoded_key)
    except TypeError:
        return raw_key
    return decoded_key


def _decode_duckdb_arrow_array(arr: Any, dtype: Any) -> list[Any]:
    """Recursively decodes a DuckDB PyArrow array into Python values using ``dtype``."""
    import uuid as _uuid

    import pyarrow as pa

    if isinstance(arr, pa.ChunkedArray):
        if arr.num_chunks == 0:
            return []
        arr = arr.combine_chunks()
    if len(arr) == 0:
        return []
    tid = _duckdb_type_id(dtype) if dtype else ""
    if tid == "time with time zone":
        return [None if v is None else _parse_duckdb_timetz_python(v) for v in arr.to_pylist()]
    if tid in ("hugeint", "uhugeint"):
        return [None if v is None else int(v) for v in arr.to_pylist()]
    if tid == "uuid":
        return [
            None
            if v is None
            else (
                v
                if isinstance(v, _uuid.UUID)
                else (_uuid.UUID(bytes=v) if isinstance(v, bytes) else _uuid.UUID(str(v)))
            )
            for v in arr.to_pylist()
        ]
    if tid == "json":
        return [
            None if v is None else (json.loads(v) if isinstance(v, str) else v)
            for v in arr.to_pylist()
        ]
    if is_month_day_nano_interval(arr.type):
        return [None if v is None else mdn_to_duration(v) for v in arr.to_pylist()]
    if pa.types.is_list(arr.type) or pa.types.is_large_list(arr.type):
        child_dtype = _duckdb_list_child_dtype(dtype, tid)
        decoded_vals = _decode_duckdb_arrow_array(arr.values, child_dtype)
        offsets = arr.offsets.to_pylist()
        nulls = arr.is_null().to_pylist()
        base = arr.offset
        return [
            None if is_null else decoded_vals[offsets[base + i] : offsets[base + i + 1]]
            for i, is_null in enumerate(nulls)
        ]
    if pa.types.is_fixed_size_list(arr.type):
        child_dtype = _duckdb_array_child_dtype(dtype, tid)
        decoded_vals = _decode_duckdb_arrow_array(arr.values, child_dtype)
        size = arr.type.list_size
        nulls = arr.is_null().to_pylist()
        base = arr.offset * size
        return [
            None if is_null else tuple(decoded_vals[base + i * size : base + (i + 1) * size])
            for i, is_null in enumerate(nulls)
        ]
    if pa.types.is_map(arr.type):
        children = _duckdb_type_children_map(dtype, "map")
        decoded_keys = _decode_duckdb_arrow_array(arr.keys, children.get("key", ""))
        decoded_items = _decode_duckdb_arrow_array(arr.items, children.get("value", ""))
        raw_keys = arr.keys.to_pylist()
        offsets = arr.offsets.to_pylist()
        nulls = arr.is_null().to_pylist()
        base = arr.offset
        return [
            None
            if is_null
            else {
                _duckdb_hashable_map_key(decoded_keys[j], raw_keys[j]): decoded_items[j]
                for j in range(offsets[base + i], offsets[base + i + 1])
            }
            for i, is_null in enumerate(nulls)
        ]
    if pa.types.is_struct(arr.type):
        dtype_fields = _duckdb_type_children_map(dtype, "struct")
        names = [f.name for f in arr.type]
        decoded_fields = [
            _decode_duckdb_arrow_array(arr.field(idx), dtype_fields.get(name, ""))
            for idx, name in enumerate(names)
        ]
        nulls = arr.is_null().to_pylist()
        return [
            None if is_null else {name: decoded_fields[idx][i] for idx, name in enumerate(names)}
            for i, is_null in enumerate(nulls)
        ]
    if pa.types.is_union(arr.type):
        dtype_members = _duckdb_type_children_map(dtype, "union")
        decoded_members = {
            code: _decode_duckdb_arrow_array(
                arr.field(idx), dtype_members.get(arr.type.field(idx).name, "")
            )
            for idx, code in enumerate(arr.type.type_codes)
        }
        codes = arr.type_codes.to_pylist()
        if arr.type.mode == "dense":
            offsets = arr.offsets.to_pylist()
            return [decoded_members[codes[i]][offsets[i]] for i in range(len(arr))]
        return [decoded_members[codes[i]][i] for i in range(len(arr))]
    return [_normalize_duckdb_value(v) for v in arr.to_pylist()]


def _records_from_duckdb_rows(
    description: Sequence[Any], rows: Sequence[Sequence[Any]]
) -> BridgeResult:
    """Builds a :class:`BridgeResult` from an already-fetched DuckDB cursor."""
    cols = [str(d[0]) for d in description]
    dtypes = [d[1] if len(d) > 1 else "" for d in description]
    records: list[dict[str, Any]] = []
    for row in rows:
        rec: dict[str, Any] = {}
        for idx, (col, val) in enumerate(zip(cols, row, strict=False)):
            dtype = dtypes[idx] if idx < len(dtypes) else ""
            rec[col] = _normalize_duckdb_value(val, dtype)
        records.append(rec)
    return BridgeResult(records, columns=cols)


def _records_from_duckdb_arrow(description: Sequence[Any], arrow_table: Any) -> BridgeResult:
    """Builds a :class:`BridgeResult` from a DuckDB PyArrow table, preserving interval months."""
    cols = [str(d[0]) for d in description]
    if arrow_table.num_rows == 0:
        return BridgeResult([], columns=cols)
    dtypes = [d[1] if len(d) > 1 else "" for d in description]
    decoded_cols = [
        _decode_duckdb_arrow_array(arrow_table.column(idx), dtypes[idx]) for idx in range(len(cols))
    ]
    num_rows = arrow_table.num_rows
    records: list[dict[str, Any]] = [
        {col: decoded_cols[col_idx][row_idx] for col_idx, col in enumerate(cols)}
        for row_idx in range(num_rows)
    ]
    return BridgeResult(records, columns=cols)


def _normalize_duckdb_value(val: Any, dtype: Any = "") -> Any:
    """Normalizes DuckDB Python values (converting ``timedelta``, ``TIMETZ``, ``UUID``, and ``JSON``)."""
    if val is None:
        return None
    tid = _duckdb_type_id(dtype) if dtype else ""
    if tid == "time with time zone":
        return _parse_duckdb_timetz_python(val)
    if tid == "json":
        if isinstance(val, str):
            return json.loads(val)
        return val
    if tid == "uuid":
        if isinstance(val, uuid.UUID):
            return val
        if isinstance(val, bytes):
            return uuid.UUID(bytes=val)
        if isinstance(val, str):
            return uuid.UUID(val)
        return val
    if isinstance(val, datetime.timedelta):
        return Duration.from_timedelta(val)
    if isinstance(val, list):
        child_dtype = _duckdb_list_child_dtype(dtype, tid)
        return [_normalize_duckdb_value(item, child_dtype) for item in val]
    if isinstance(val, tuple):
        child_dtype = _duckdb_array_child_dtype(dtype, tid)
        return tuple(_normalize_duckdb_value(item, child_dtype) for item in val)
    if isinstance(val, dict):
        if tid == "map":
            children = _duckdb_type_children_map(dtype, "map")
            key_dtype = children.get("key", "")
            val_dtype = children.get("value", "")
            return {
                _duckdb_hashable_map_key(_normalize_duckdb_value(k, key_dtype), k): (
                    _normalize_duckdb_value(v, val_dtype)
                )
                for k, v in val.items()
            }
        dtype_fields = _duckdb_type_children_map(dtype, "struct")
        return {k: _normalize_duckdb_value(v, dtype_fields.get(k, "")) for k, v in val.items()}
    if tid == "union" and isinstance(val, str):
        if _duckdb_type_has(dtype, _DUCKDB_TIMETZ_TYPE_IDS):
            try:
                return _parse_duckdb_timetz_python(val)
            except (TypeError, ValueError):
                pass
        if _duckdb_type_has(dtype, _DUCKDB_JSON_TYPE_IDS) and not _duckdb_type_has(
            dtype, frozenset({"varchar"})
        ):
            return json.loads(val)
    return val
