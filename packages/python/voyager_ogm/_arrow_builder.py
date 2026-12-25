"""Canonical Python-to-Arrow builder matching ``voyager-drivers/src/value/arrow.rs``.

Builds ``pyarrow.RecordBatch`` and ``pyarrow.Table`` objects from decoded Python
bridge rows using the exact Arrow column types, nullability, recursive child
field metadata, and JSON fallbacks defined in ``spec/values/contract.md``.
"""

from __future__ import annotations

import datetime
import json
import uuid
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from decimal import Decimal
from typing import Any

import pyarrow as pa

from voyager_ogm._voyager_rs import (
    ARROW_EXTENSION_NAME,
    ARROW_UUID_EXTENSION,
    META_ENCODING_JSON,
    META_KIND_NODE,
    META_KIND_PATH,
    META_KIND_RELATIONSHIP,
    META_TYPE_DATE,
    META_TYPE_DATETIME_TZ,
    META_TYPE_DECIMAL,
    META_TYPE_DURATION,
    META_TYPE_HUGEINT,
    META_TYPE_JSON,
    META_TYPE_LOCAL_DATETIME,
    META_TYPE_POINT,
    META_TYPE_TIME_TZ,
    META_TYPE_UUID,
    VOYAGER_META_ENCODING,
    VOYAGER_META_KIND,
    VOYAGER_META_TYPE,
)
from voyager_ogm.entities import (
    GraphNode,
    GraphPath,
    GraphRelationship,
    _NanoTemporalText,
    json_default,
)
from voyager_ogm.types import Duration, Json, Point

_INT64_MIN = -(2**63)
_INT64_MAX = 2**63 - 1
_I32_MAX = 2**31 - 1
_DECIMAL128_MAX_ABS = 10**38 - 1

_VOYAGER_META_TYPE_B = VOYAGER_META_TYPE.encode()
_VOYAGER_META_ENCODING_B = VOYAGER_META_ENCODING.encode()
_VOYAGER_META_KIND_B = VOYAGER_META_KIND.encode()
_ARROW_EXTENSION_NAME_B = ARROW_EXTENSION_NAME.encode()
_ARROW_UUID_EXTENSION_B = ARROW_UUID_EXTENSION.encode()

_META_TYPE_DATE_B = META_TYPE_DATE.encode()
_META_TYPE_TIME_TZ_B = META_TYPE_TIME_TZ.encode()
_META_TYPE_LOCAL_DATETIME_B = META_TYPE_LOCAL_DATETIME.encode()
_META_TYPE_DATETIME_TZ_B = META_TYPE_DATETIME_TZ.encode()
_META_TYPE_DURATION_B = META_TYPE_DURATION.encode()
_META_TYPE_DECIMAL_B = META_TYPE_DECIMAL.encode()
_META_TYPE_UUID_B = META_TYPE_UUID.encode()
_META_TYPE_HUGEINT_B = META_TYPE_HUGEINT.encode()
_META_TYPE_POINT_B = META_TYPE_POINT.encode()
_META_TYPE_JSON_B = META_TYPE_JSON.encode()
_META_ENCODING_JSON_B = META_ENCODING_JSON.encode()
_META_KIND_NODE_B = META_KIND_NODE.encode()
_META_KIND_RELATIONSHIP_B = META_KIND_RELATIONSHIP.encode()
_META_KIND_PATH_B = META_KIND_PATH.encode()

_POINT_FIELDS: tuple[pa.Field, ...] = (
    pa.field("srid", pa.int64(), nullable=False),
    pa.field("x", pa.float64(), nullable=False),
    pa.field("y", pa.float64(), nullable=False),
    pa.field("z", pa.float64(), nullable=True),
)

_DURATION_FIELDS: tuple[pa.Field, ...] = (
    pa.field("months", pa.int64(), nullable=False),
    pa.field("days", pa.int64(), nullable=False),
    pa.field("seconds", pa.int64(), nullable=False),
    pa.field("nanoseconds", pa.int64(), nullable=False),
)


@dataclass(frozen=True)
class AgeColumnHint:
    """Apache AGE ``agtype`` column hint (promotes int/float, forces JSON lists)."""


@dataclass(frozen=True)
class JsonColumnHint:
    """Explicit JSON text column hint (``voyager.encoding=json`` plus optional ``voyager.type``)."""

    meta_type: str | None = META_TYPE_JSON


@dataclass(frozen=True)
class PgDecimalHint:
    """PostgreSQL ``NUMERIC`` / ``DECIMAL`` hint with optional declared scale."""

    scale: int | None = None


@dataclass(frozen=True)
class PgDecimalTextHint:
    """Streaming unconstrained PostgreSQL ``NUMERIC`` hint (``Utf8`` + ``voyager.type=decimal``)."""


@dataclass(frozen=True)
class PgLocalTimeUsHint:
    """PostgreSQL ``TIME`` column hint (microsecond ``Time64(Microsecond)`` resolution)."""


@dataclass(frozen=True)
class PgEmptyTypedHint:
    """PostgreSQL scalar column hint preserving typed schema on empty/all-NULL results."""

    kind: str


@dataclass(frozen=True)
class PgArrayHint:
    """PostgreSQL array column hint carrying the element's column hint."""

    elem_hint: ArrowColumnHint | None


ArrowColumnHint = (
    AgeColumnHint
    | JsonColumnHint
    | PgDecimalHint
    | PgDecimalTextHint
    | PgLocalTimeUsHint
    | PgEmptyTypedHint
    | PgArrayHint
)

_PG_ARRAY_ELEM_OIDS: dict[int, int] = {
    1000: 16,
    1001: 17,
    1005: 21,
    1007: 23,
    1016: 20,
    1021: 700,
    1022: 701,
    1231: 1700,
    1003: 25,
    1009: 25,
    1014: 25,
    1015: 25,
    1041: 25,
    651: 25,
    1028: 25,
    1182: 1082,
    1183: 1083,
    1270: 1266,
    1115: 1114,
    1185: 1184,
    1187: 1186,
    199: 114,
    3807: 3802,
    2951: 2950,
}


def _pg_scalar_oid_hint(
    oid: int, scale: int | None = None, *, streaming: bool = False
) -> ArrowColumnHint | None:
    """Maps a PostgreSQL scalar type OID to its canonical ``ArrowColumnHint``."""
    if oid == 16:
        return PgEmptyTypedHint("bool")
    if oid in (20, 21, 23):
        return PgEmptyTypedHint("int")
    if oid in (700, 701):
        return PgEmptyTypedHint("float")
    if oid == 1700:
        if streaming and (scale is None or scale < 0):
            return PgDecimalTextHint()
        return PgDecimalHint(scale=scale)
    if oid == 2950:
        return PgEmptyTypedHint("uuid")
    if oid == 17:
        return PgEmptyTypedHint("bytes")
    if oid == 1082:
        return PgEmptyTypedHint("date")
    if oid == 1083:
        return PgLocalTimeUsHint()
    if oid == 1266:
        return PgEmptyTypedHint("time_tz")
    if oid == 1114:
        return PgEmptyTypedHint("timestamp_us")
    if oid == 1184:
        return PgEmptyTypedHint("timestamp_tz_utc")
    if oid == 1186:
        return PgEmptyTypedHint("duration_us")
    if oid in (114, 3802):
        return JsonColumnHint(meta_type=META_TYPE_JSON)
    if oid in (19, 25, 26, 650, 869, 1042, 1043):
        return PgEmptyTypedHint("str")
    return None


def pg_column_hints_from_description(
    description: Sequence[Any] | None,
    *,
    agtype_oid: int | None = None,
    streaming: bool = False,
) -> tuple[ArrowColumnHint | None, ...]:
    """Extracts per-column ``ArrowColumnHint`` values from a psycopg cursor description."""
    if not description:
        return ()
    hints: list[ArrowColumnHint | None] = []
    for item in description:
        type_code = getattr(item, "type_code", None)
        if not isinstance(type_code, int):
            type_code = getattr(type_code, "oid", None)
        if not isinstance(type_code, int) and isinstance(item, (list, tuple)) and len(item) > 1:
            raw_code = item[1]
            type_code = raw_code if isinstance(raw_code, int) else getattr(raw_code, "oid", None)
        if not isinstance(type_code, int):
            hints.append(None)
            continue
        if agtype_oid is not None and type_code == agtype_oid:
            hints.append(AgeColumnHint())
            continue
        scale = getattr(item, "scale", None)
        if not isinstance(scale, int):
            scale = (
                item[5]
                if isinstance(item, (list, tuple)) and len(item) > 5 and isinstance(item[5], int)
                else None
            )
        elem_oid = _PG_ARRAY_ELEM_OIDS.get(type_code)
        if elem_oid is not None:
            elem_hint = _pg_scalar_oid_hint(elem_oid, scale=scale, streaming=streaming)
            hints.append(PgArrayHint(elem_hint=elem_hint or PgEmptyTypedHint("str")))
            continue
        hints.append(_pg_scalar_oid_hint(type_code, scale=scale, streaming=streaming))
    return tuple(hints)


def _uuid_arrow_type() -> pa.DataType:
    """Returns PyArrow's native ``arrow.uuid`` extension type when available."""
    uuid_fn = getattr(pa, "uuid", None)
    if callable(uuid_fn):
        return uuid_fn()
    return pa.binary(16)


def _uuid_field_metadata() -> dict[bytes, bytes]:
    """Returns canonical Voyager metadata for a UUID field.

    PyArrow's built-in ``pa.uuid()`` already carries the ``arrow.uuid``
    extension identity (matching native C-stream import metadata); only older
    PyArrow releases using the ``binary(16)`` fallback need the explicit key.
    """
    if callable(getattr(pa, "uuid", None)):
        return {_VOYAGER_META_TYPE_B: _META_TYPE_UUID_B}
    return {
        _ARROW_EXTENSION_NAME_B: _ARROW_UUID_EXTENSION_B,
        _VOYAGER_META_TYPE_B: _META_TYPE_UUID_B,
    }


def _strip_json_wrappers(value: Any) -> Any:
    """Recursively unwraps ``Json(...)`` markers before JSON encoding."""
    if isinstance(value, Json):
        return _strip_json_wrappers(value.value)
    if isinstance(value, Mapping) and not isinstance(value, (GraphNode, GraphRelationship)):
        return {k: _strip_json_wrappers(v) for k, v in value.items()}
    if isinstance(value, tuple):
        return [_strip_json_wrappers(v) for v in value]
    if isinstance(value, list):
        return [_strip_json_wrappers(v) for v in value]
    return value


def _is_valid_arrow_tz(zone_key: str) -> bool:
    """Returns whether PyArrow accepts ``zone_key`` as a timestamp timezone."""
    try:
        pa.timestamp("us", tz=zone_key)
        return True
    except Exception:
        return False


def _zoneinfo_key(dt: datetime.datetime) -> str | None:
    """Returns a ``ZoneInfo.key`` string if present on ``dt.tzinfo``."""
    key = getattr(dt.tzinfo, "key", None)
    return key if isinstance(key, str) and key else None


def _datetime_epoch_nanos(val: Any) -> int | None:
    """Returns UTC/naive epoch nanoseconds for a datetime or nanosecond temporal text."""
    if val is None:
        return None
    if isinstance(val, _NanoTemporalText):
        epoch = getattr(val, "arrow_epoch_nanos", None)
        return epoch if isinstance(epoch, int) else None
    if isinstance(val, datetime.datetime):
        utc = val.astimezone(datetime.UTC) if val.tzinfo is not None else val
        utc = utc.replace(tzinfo=None)
        delta = utc - datetime.datetime(1970, 1, 1)
        return (delta.days * 86_400 + delta.seconds) * 1_000_000_000 + delta.microseconds * 1_000
    return None


def _time_value_units(val: Any, unit: str) -> int | None:
    """Returns a time value in the requested Arrow resolution (us or ns)."""
    if val is None:
        return None
    if isinstance(val, _NanoTemporalText):
        nanos = int(getattr(val, "arrow_nanos", 0))
    elif isinstance(val, datetime.time):
        nanos = (
            val.hour * 3_600 + val.minute * 60 + val.second
        ) * 1_000_000_000 + val.microsecond * 1_000
    else:
        return None
    return nanos // 1_000 if unit == "us" else nanos


def _datetime_epoch_nanos_fit_int64(values: Sequence[Any]) -> bool:
    """Returns whether every temporal value fits an int64 nanosecond Arrow timestamp."""
    for val in values:
        if val is None:
            continue
        nanos = _datetime_epoch_nanos(val)
        if not isinstance(nanos, int) or not (_INT64_MIN <= nanos <= _INT64_MAX):
            return False
    return True


def _classify_scalar(val: Any) -> tuple[str, str | None] | None:
    """Classifies one non-null Python value into a canonical scalar kind tuple."""
    if val is None:
        return None
    if isinstance(val, Json):
        return ("json", None)
    if isinstance(val, _NanoTemporalText):
        kind = getattr(val, "arrow_kind", None)
        tz = getattr(val, "arrow_tz", None)
        if kind in ("local_time", "time_tz", "local_datetime"):
            return (kind, None)
        if kind == "datetime_offset":
            return ("datetime_offset", tz if isinstance(tz, str) else None)
        if kind == "datetime_zone":
            return (
                "datetime_zone",
                tz if isinstance(tz, str) and _is_valid_arrow_tz(tz) else None,
            )
    if isinstance(val, bool):
        return ("bool", None)
    if isinstance(val, int):
        if _INT64_MIN <= val <= _INT64_MAX:
            return ("int", None)
        return ("hugeint", None)
    if isinstance(val, float):
        return ("float", None)
    if isinstance(val, str):
        return ("str", None)
    if isinstance(val, (bytes, bytearray)):
        return ("bytes", None)
    if isinstance(val, Decimal):
        return ("decimal", None)
    if isinstance(val, uuid.UUID):
        return ("uuid", None)
    if isinstance(val, datetime.datetime):
        if val.tzinfo is None:
            return ("local_datetime", None)
        zone_key = _zoneinfo_key(val)
        if zone_key is not None:
            return ("datetime_zone", zone_key if _is_valid_arrow_tz(zone_key) else None)
        offset = val.utcoffset()
        if offset == datetime.timedelta(0):
            return ("datetime_offset", "UTC")
        return ("datetime_offset", None)
    if isinstance(val, datetime.date):
        return ("date", None)
    if isinstance(val, datetime.time):
        if val.tzinfo is None:
            return ("local_time", None)
        return ("time_tz", None)
    if isinstance(val, (Duration, datetime.timedelta)):
        return ("duration", None)
    if isinstance(val, Point):
        return ("point", None)
    return ("mixed", None)


def _merge_scalar_kind(
    cur: tuple[str, str | None] | None,
    nxt: tuple[str, str | None],
    *,
    promote_int_float: bool,
) -> tuple[str, str | None]:
    """Merges two classified scalar kinds matching ``arrow.rs::merge_scalar_kind``."""
    if cur is None or cur == nxt:
        return nxt
    ck, cz = cur
    nk, nz = nxt
    if {ck, nk} == {"int", "hugeint"}:
        return ("hugeint", None)
    if promote_int_float and {ck, nk} == {"int", "float"}:
        return ("float", None)
    if {ck, nk} == {"local_time", "time_tz"}:
        return ("time_tz", None)
    if ck == "datetime_offset" and nk == "datetime_offset":
        if cz is not None and cz == nz:
            return ("datetime_offset", cz)
        return ("datetime_mixed", None)
    if ck == "datetime_zone" and nk == "datetime_zone":
        if cz is not None and cz == nz:
            return ("datetime_zone", cz)
        return ("datetime_mixed", None)
    dt_kinds = {"local_datetime", "datetime_offset", "datetime_zone", "datetime_mixed"}
    if ck in dt_kinds and nk in dt_kinds:
        return ("datetime_mixed", None)
    return ("mixed", None)


def _build_empty_typed_column(name: str, kind: str, count: int) -> tuple[pa.Field, pa.Array]:
    """Builds an all-null (or 0-row) typed Arrow column matching ``EmptyColumnKind``."""
    nulls: list[Any] = [None] * count
    if kind == "bool":
        return pa.field(name, pa.bool_(), nullable=True), pa.array(nulls, type=pa.bool_())
    if kind == "int":
        return pa.field(name, pa.int64(), nullable=True), pa.array(nulls, type=pa.int64())
    if kind == "float":
        return pa.field(name, pa.float64(), nullable=True), pa.array(nulls, type=pa.float64())
    if kind == "bytes":
        return pa.field(name, pa.binary(), nullable=True), pa.array(nulls, type=pa.binary())
    if kind == "str":
        return pa.field(name, pa.string(), nullable=True), pa.array(nulls, type=pa.string())
    if kind == "uuid":
        utype = _uuid_arrow_type()
        return (
            pa.field(name, utype, nullable=True, metadata=_uuid_field_metadata()),
            pa.array(nulls, type=utype),
        )
    if kind == "date":
        return pa.field(name, pa.date32(), nullable=True), pa.array(nulls, type=pa.date32())
    if kind == "time_us":
        return (
            pa.field(name, pa.time64("us"), nullable=True),
            pa.array(nulls, type=pa.time64("us")),
        )
    if kind == "time_tz":
        return (
            pa.field(
                name,
                pa.string(),
                nullable=True,
                metadata={_VOYAGER_META_TYPE_B: _META_TYPE_TIME_TZ_B},
            ),
            pa.array(nulls, type=pa.string()),
        )
    if kind == "timestamp_us":
        return (
            pa.field(name, pa.timestamp("us"), nullable=True),
            pa.array(nulls, type=pa.timestamp("us")),
        )
    if kind == "timestamp_tz_utc":
        return (
            pa.field(name, pa.timestamp("us", tz="UTC"), nullable=True),
            pa.array(nulls, type=pa.timestamp("us", tz="UTC")),
        )
    if kind == "duration_us":
        return (
            pa.field(name, pa.duration("us"), nullable=True),
            pa.array(nulls, type=pa.duration("us")),
        )
    if kind == "json":
        return (
            pa.field(
                name,
                pa.string(),
                nullable=True,
                metadata={
                    _VOYAGER_META_ENCODING_B: _META_ENCODING_JSON_B,
                    _VOYAGER_META_TYPE_B: _META_TYPE_JSON_B,
                },
            ),
            pa.array(nulls, type=pa.string()),
        )
    return pa.field(name, pa.string(), nullable=True), pa.array(nulls, type=pa.string())


def _duration_from_value(val: Any) -> Duration | None:
    """Coerces a ``Duration`` or ``datetime.timedelta`` to ``Duration``."""
    if val is None:
        return None
    if isinstance(val, Duration):
        return val
    if isinstance(val, datetime.timedelta):
        return Duration.from_timedelta(val)
    return None


def _duration_micros(dur: Duration) -> int | None:
    """Returns total microseconds if non-calendar, non-negative, and fitting ``int64``."""
    if (
        dur.months != 0
        or dur.days != 0
        or dur.seconds < 0
        or dur.nanoseconds < 0
        or dur.nanoseconds % 1_000 != 0
    ):
        return None
    total = dur.seconds * 1_000_000 + dur.nanoseconds // 1_000
    return total if _INT64_MIN <= total <= _INT64_MAX else None


def _duration_nanos(dur: Duration) -> int | None:
    """Returns total nanoseconds if non-calendar, non-negative, and fitting ``int64``."""
    if dur.months != 0 or dur.days != 0 or dur.seconds < 0 or dur.nanoseconds < 0:
        return None
    total = dur.seconds * 1_000_000_000 + dur.nanoseconds
    return total if _INT64_MIN <= total <= _INT64_MAX else None


def _build_duration_column(name: str, values: Sequence[Any]) -> tuple[pa.Field, pa.Array]:
    """Builds a ``Duration(us|ns)`` or ``Struct`` duration column matching ``arrow.rs``."""
    durs = [_duration_from_value(v) for v in values]
    us_vals = [None if d is None else _duration_micros(d) for d in durs]
    if all((d is None) == (u is None) for d, u in zip(durs, us_vals, strict=True)):
        return (
            pa.field(name, pa.duration("us"), nullable=True),
            pa.array(us_vals, type=pa.duration("us")),
        )
    ns_vals = [None if d is None else _duration_nanos(d) for d in durs]
    if all((d is None) == (n is None) for d, n in zip(durs, ns_vals, strict=True)):
        return (
            pa.field(name, pa.duration("ns"), nullable=True),
            pa.array(ns_vals, type=pa.duration("ns")),
        )
    months = [0 if d is None else d.months for d in durs]
    days = [0 if d is None else d.days for d in durs]
    seconds = [0 if d is None else d.seconds for d in durs]
    nanos = [0 if d is None else d.nanoseconds for d in durs]
    is_null = [d is None for d in durs]
    mask = pa.array(is_null, type=pa.bool_()) if any(is_null) else None
    arr = pa.StructArray.from_arrays(
        [
            pa.array(months, type=pa.int64()),
            pa.array(days, type=pa.int64()),
            pa.array(seconds, type=pa.int64()),
            pa.array(nanos, type=pa.int64()),
        ],
        fields=list(_DURATION_FIELDS),
        mask=mask,
    )
    field = pa.field(
        name,
        arr.type,
        nullable=True,
        metadata={_VOYAGER_META_TYPE_B: _META_TYPE_DURATION_B},
    )
    return field, arr


def _build_point_column(name: str, values: Sequence[Any]) -> tuple[pa.Field, pa.Array]:
    """Builds a ``Struct{srid, x, y, z}`` spatial column tagged ``voyager.type=point``."""
    srids: list[int] = []
    xs: list[float] = []
    ys: list[float] = []
    zs: list[float | None] = []
    is_null: list[bool] = []
    for val in values:
        if val is None:
            srids.append(0)
            xs.append(0.0)
            ys.append(0.0)
            zs.append(None)
            is_null.append(True)
        else:
            srids.append(int(val.srid))
            xs.append(float(val.x))
            ys.append(float(val.y))
            z_raw = val.z if val.z is not None else val.height
            zs.append(float(z_raw) if z_raw is not None else None)
            is_null.append(False)
    mask = pa.array(is_null, type=pa.bool_()) if any(is_null) else None
    arr = pa.StructArray.from_arrays(
        [
            pa.array(srids, type=pa.int64()),
            pa.array(xs, type=pa.float64()),
            pa.array(ys, type=pa.float64()),
            pa.array(zs, type=pa.float64()),
        ],
        fields=list(_POINT_FIELDS),
        mask=mask,
    )
    field = pa.field(
        name,
        arr.type,
        nullable=True,
        metadata={_VOYAGER_META_TYPE_B: _META_TYPE_POINT_B},
    )
    return field, arr


def _decimal_fits_128(values: Sequence[Any], min_scale: int | None) -> int | None:
    """Returns ``Decimal128(38, scale)`` scale if every value fits, else ``None``."""
    max_scale = min_scale if (min_scale is not None and min_scale >= 0) else 0
    if max_scale > 38:
        return None
    parsed: list[tuple[int, int]] = []
    for val in values:
        if val is None:
            continue
        dec = val if isinstance(val, Decimal) else Decimal(str(val))
        if not dec.is_finite():
            return None
        tup = dec.as_tuple()
        exp = tup.exponent
        if not isinstance(exp, int):
            return None
        scale = max(0, -exp)
        extra_zeros = max(0, exp)
        if scale > max_scale:
            max_scale = scale
        if max_scale > 38:
            return None
        digits_len = len(tup.digits) + extra_zeros
        parsed.append((digits_len, scale))
    for digits_len, scale in parsed:
        if digits_len + (max_scale - scale) > 38:
            return None
    return max_scale


def _build_decimal_column(
    name: str, values: Sequence[Any], hint: ArrowColumnHint | None
) -> tuple[pa.Field, pa.Array]:
    """Builds a ``Decimal128(38, scale)`` column or ``Utf8`` + ``voyager.type=decimal`` fallback."""
    min_scale = hint.scale if isinstance(hint, PgDecimalHint) else None
    scale = _decimal_fits_128(values, min_scale)
    if scale is not None:
        dec_vals = [
            None if v is None else (v if isinstance(v, Decimal) else Decimal(str(v)))
            for v in values
        ]
        dtype = pa.decimal128(38, scale)
        return pa.field(name, dtype, nullable=True), pa.array(dec_vals, type=dtype)
    txt_vals = [None if v is None else str(v) for v in values]
    return (
        pa.field(
            name,
            pa.string(),
            nullable=True,
            metadata={_VOYAGER_META_TYPE_B: _META_TYPE_DECIMAL_B},
        ),
        pa.array(txt_vals, type=pa.string()),
    )


def _format_iso_time_value(val: Any) -> str:
    """Formats a ``datetime.time`` (or passthrough string) as canonical ISO-8601 text."""
    if isinstance(val, str):
        return val
    return val.isoformat()


def _format_iso_datetime_value(val: Any) -> str:
    """Formats a ``datetime.datetime`` (or passthrough string) as canonical ISO-8601 text."""
    if isinstance(val, str):
        return val
    return val.isoformat()


def _build_json_column(
    name: str,
    values: Sequence[Any],
    *,
    meta_type: str | None = None,
    node_count: int = 0,
    rel_count: int = 0,
    path_count: int = 0,
    non_null_count: int = 0,
) -> tuple[pa.Field, pa.Array]:
    """Builds a ``Utf8`` JSON column with ``voyager.encoding=json`` and optional ``kind``/``type``."""
    encoded = [
        None if v is None else json.dumps(_strip_json_wrappers(v), default=json_default)
        for v in values
    ]
    meta: dict[bytes, bytes] = {_VOYAGER_META_ENCODING_B: _META_ENCODING_JSON_B}
    if meta_type is not None:
        meta[_VOYAGER_META_TYPE_B] = meta_type.encode()
    if non_null_count > 0:
        if node_count == non_null_count:
            meta[_VOYAGER_META_KIND_B] = _META_KIND_NODE_B
        elif rel_count == non_null_count:
            meta[_VOYAGER_META_KIND_B] = _META_KIND_RELATIONSHIP_B
        elif path_count == non_null_count:
            meta[_VOYAGER_META_KIND_B] = _META_KIND_PATH_B
    return (
        pa.field(name, pa.string(), nullable=True, metadata=meta),
        pa.array(encoded, type=pa.string()),
    )


def _build_datetime_tz_fallback(name: str, values: Sequence[Any]) -> tuple[pa.Field, pa.Array]:
    """Builds a ``Utf8`` + ``voyager.type=datetime_tz`` fallback column."""
    encoded = [None if v is None else _format_iso_datetime_value(v) for v in values]
    return (
        pa.field(
            name,
            pa.string(),
            nullable=True,
            metadata={_VOYAGER_META_TYPE_B: _META_TYPE_DATETIME_TZ_B},
        ),
        pa.array(encoded, type=pa.string()),
    )


def _build_typed_scalar_column(
    name: str,
    kind: tuple[str, str | None],
    values: Sequence[Any],
    hint: ArrowColumnHint | None,
) -> tuple[pa.Field, pa.Array]:
    """Builds a homogeneous scalar Arrow column matching ``arrow.rs::build_typed_scalar_column``."""
    skind, tz = kind
    if skind == "bool":
        return pa.field(name, pa.bool_(), nullable=True), pa.array(
            [None if v is None else bool(v) for v in values], type=pa.bool_()
        )
    if skind == "int":
        return pa.field(name, pa.int64(), nullable=True), pa.array(
            [None if v is None else int(v) for v in values], type=pa.int64()
        )
    if skind == "hugeint":
        fits = all(v is None or abs(int(v)) <= _DECIMAL128_MAX_ABS for v in values)
        if fits:
            dtype = pa.decimal128(38, 0)
            return (
                pa.field(
                    name,
                    dtype,
                    nullable=True,
                    metadata={_VOYAGER_META_TYPE_B: _META_TYPE_HUGEINT_B},
                ),
                pa.array([None if v is None else Decimal(int(v)) for v in values], type=dtype),
            )
        return (
            pa.field(
                name,
                pa.string(),
                nullable=True,
                metadata={_VOYAGER_META_TYPE_B: _META_TYPE_HUGEINT_B},
            ),
            pa.array([None if v is None else str(v) for v in values], type=pa.string()),
        )
    if skind == "float":
        return pa.field(name, pa.float64(), nullable=True), pa.array(
            [None if v is None else float(v) for v in values], type=pa.float64()
        )
    if skind == "str":
        return pa.field(name, pa.string(), nullable=True), pa.array(
            [None if v is None else str(v) for v in values], type=pa.string()
        )
    if skind == "bytes":
        total_bytes = sum(len(v) for v in values if v is not None)
        btype = pa.large_binary() if total_bytes > _I32_MAX else pa.binary()
        return pa.field(name, btype, nullable=True), pa.array(
            [None if v is None else bytes(v) for v in values], type=btype
        )
    if skind == "decimal":
        return _build_decimal_column(name, values, hint)
    if skind == "uuid":
        utype = _uuid_arrow_type()
        raw_bytes = [
            None
            if v is None
            else (v.bytes if isinstance(v, uuid.UUID) else uuid.UUID(str(v)).bytes)
            for v in values
        ]
        return (
            pa.field(name, utype, nullable=True, metadata=_uuid_field_metadata()),
            pa.array(raw_bytes, type=utype),
        )
    if skind == "json":
        return _build_json_column(name, values, meta_type=META_TYPE_JSON)
    if skind == "date":
        try:
            return pa.field(name, pa.date32(), nullable=True), pa.array(values, type=pa.date32())
        except Exception:
            return (
                pa.field(
                    name,
                    pa.string(),
                    nullable=True,
                    metadata={_VOYAGER_META_TYPE_B: _META_TYPE_DATE_B},
                ),
                pa.array(
                    [None if v is None else v.isoformat() for v in values],
                    type=pa.string(),
                ),
            )
    if skind == "local_time":
        unit = "us" if isinstance(hint, PgLocalTimeUsHint) else "ns"
        ttype = pa.time64(unit)
        if any(isinstance(v, _NanoTemporalText) for v in values):
            units = [_time_value_units(v, unit) for v in values]
            return pa.field(name, ttype, nullable=True), pa.array(units, type=ttype)
        return pa.field(name, ttype, nullable=True), pa.array(values, type=ttype)
    if skind == "time_tz":
        return (
            pa.field(
                name,
                pa.string(),
                nullable=True,
                metadata={_VOYAGER_META_TYPE_B: _META_TYPE_TIME_TZ_B},
            ),
            pa.array(
                [None if v is None else _format_iso_time_value(v) for v in values],
                type=pa.string(),
            ),
        )
    if skind == "local_datetime":
        if any(isinstance(v, _NanoTemporalText) for v in values):
            if _datetime_epoch_nanos_fit_int64(values):
                tstype = pa.timestamp("ns")
                return (
                    pa.field(name, tstype, nullable=True),
                    pa.array([_datetime_epoch_nanos(v) for v in values], type=tstype),
                )
            return (
                pa.field(
                    name,
                    pa.string(),
                    nullable=True,
                    metadata={_VOYAGER_META_TYPE_B: _META_TYPE_LOCAL_DATETIME_B},
                ),
                pa.array(
                    [None if v is None else _format_iso_datetime_value(v) for v in values],
                    type=pa.string(),
                ),
            )
        for unit in ("us", "ns"):
            try:
                tstype = pa.timestamp(unit)
                return pa.field(name, tstype, nullable=True), pa.array(values, type=tstype)
            except Exception:
                continue
        return (
            pa.field(
                name,
                pa.string(),
                nullable=True,
                metadata={_VOYAGER_META_TYPE_B: _META_TYPE_LOCAL_DATETIME_B},
            ),
            pa.array(
                [None if v is None else v.isoformat() for v in values],
                type=pa.string(),
            ),
        )
    if skind in ("datetime_offset", "datetime_zone") and tz is not None:
        if any(isinstance(v, _NanoTemporalText) for v in values):
            if _datetime_epoch_nanos_fit_int64(values):
                tstype = pa.timestamp("ns", tz=tz)
                return (
                    pa.field(name, tstype, nullable=True),
                    pa.array([_datetime_epoch_nanos(v) for v in values], type=tstype),
                )
            return _build_datetime_tz_fallback(name, values)
        norm_vals = [
            v.astimezone(datetime.UTC) if (v is not None and tz == "UTC") else v for v in values
        ]
        for unit in ("us", "ns"):
            try:
                tstype = pa.timestamp(unit, tz=tz)
                return pa.field(name, tstype, nullable=True), pa.array(norm_vals, type=tstype)
            except Exception:
                continue
        return _build_datetime_tz_fallback(name, values)
    if skind in ("datetime_offset", "datetime_zone", "datetime_mixed"):
        return _build_datetime_tz_fallback(name, values)
    if skind == "duration":
        return _build_duration_column(name, values)
    if skind == "point":
        return _build_point_column(name, values)
    return _build_json_column(name, values)


def _infer_homogeneous_list_depth(
    values: Sequence[Any],
    *,
    allow_empty_leaves: bool = False,
) -> int | None:
    """Returns uniform list nesting depth if all leaves are homogeneous typed scalars."""
    current = [v for v in values if v is not None]
    if not current:
        return 1 if allow_empty_leaves else None
    depth = 0
    while current and all(isinstance(v, list) for v in current):
        depth += 1
        nxt = [item for lst in current for item in lst if item is not None]
        if not nxt:
            return depth if allow_empty_leaves else None
        current = nxt
    if depth == 0:
        return None
    if any(
        isinstance(v, (list, tuple, Mapping, GraphNode, GraphRelationship, GraphPath))
        for v in current
    ):
        return None
    leaf_kind: tuple[str, str | None] | None = None
    for v in current:
        k = _classify_scalar(v)
        if k is None or k[0] == "mixed":
            return None
        leaf_kind = _merge_scalar_kind(leaf_kind, k, promote_int_float=False)
        if leaf_kind[0] == "mixed":
            return None
    return depth


def _wrap_list_level(
    name: str,
    child_field: pa.Field,
    child_array: pa.Array,
    lengths: Sequence[int | None],
) -> tuple[pa.Field, pa.Array]:
    """Wraps ``child_array`` into an Arrow ``ListArray``, preserving child metadata."""
    offsets = [0]
    offset = 0
    is_null: list[bool] = []
    has_null = False
    for length in lengths:
        if length is None:
            has_null = True
            is_null.append(True)
        else:
            offset += length
            is_null.append(False)
        offsets.append(offset)
    list_type = pa.list_(child_field)
    list_field = pa.field(name, list_type, nullable=True)
    mask = pa.array(is_null, type=pa.bool_()) if has_null else None
    list_arr = pa.ListArray.from_arrays(
        pa.array(offsets, type=pa.int32()),
        child_array,
        type=list_type,
        mask=mask,
    )
    return list_field, list_arr


def _build_nested_list_column(
    name: str,
    values: Sequence[Any],
    depth: int,
    leaf_hint: ArrowColumnHint | None,
) -> tuple[pa.Field, pa.Array]:
    """Unrolls ``depth`` list levels, builds the leaf array, and re-wraps ``ListArray``s."""
    level_lengths: list[list[int | None]] = []
    current: list[Any] = list(values)
    for _ in range(depth):
        lengths: list[int | None] = []
        nxt: list[Any] = []
        for cell in current:
            if cell is None:
                lengths.append(None)
            else:
                lengths.append(len(cell))
                nxt.extend(cell)
        level_lengths.append(lengths)
        current = nxt

    child_field, child_array = _build_column_values("item", current, leaf_hint)
    for level in range(depth - 1, -1, -1):
        field_name = name if level == 0 else "item"
        child_field, child_array = _wrap_list_level(
            field_name, child_field, child_array, level_lengths[level]
        )
    return child_field, child_array


def _build_column_values(
    name: str,
    values: Sequence[Any],
    hint: ArrowColumnHint | None,
) -> tuple[pa.Field, pa.Array]:
    """Builds one canonical Arrow ``(Field, Array)`` column from Python values."""
    count = len(values)

    if isinstance(hint, PgArrayHint):
        non_null_cells = [v for v in values if v is not None]
        if not non_null_cells:
            return _build_nested_list_column(name, values, 1, hint.elem_hint)
        if isinstance(hint.elem_hint, JsonColumnHint):
            depth = 0
            cur = non_null_cells
            while cur and all(isinstance(v, list) for v in cur):
                depth += 1
                cur = [item for lst in cur for item in lst if item is not None]
            if depth >= 1 and not any(isinstance(v, list) for v in cur):
                return _build_nested_list_column(name, values, depth, hint.elem_hint)
            return _build_json_column(name, values, meta_type=hint.elem_hint.meta_type)
        inferred_depth = _infer_homogeneous_list_depth(values, allow_empty_leaves=True)
        if inferred_depth is not None:
            return _build_nested_list_column(name, values, inferred_depth, hint.elem_hint)
        return _build_json_column(name, values)

    if isinstance(hint, JsonColumnHint):
        return _build_json_column(name, values, meta_type=hint.meta_type)

    if isinstance(hint, PgDecimalTextHint):
        txt_vals = [None if v is None else str(v) for v in values]
        return (
            pa.field(
                name,
                pa.string(),
                nullable=True,
                metadata={_VOYAGER_META_TYPE_B: _META_TYPE_DECIMAL_B},
            ),
            pa.array(txt_vals, type=pa.string()),
        )

    if isinstance(hint, PgDecimalHint):
        return _build_decimal_column(name, values, hint)

    promote_int_float = isinstance(hint, AgeColumnHint)
    force_json_lists = isinstance(hint, AgeColumnHint)

    scalar_kind: tuple[str, str | None] | None = None
    node_count = 0
    rel_count = 0
    path_count = 0
    non_null_count = 0
    list_count = 0

    for val in values:
        if val is None:
            continue
        non_null_count += 1
        if isinstance(val, list):
            list_count += 1
            scalar_kind = _merge_scalar_kind(
                scalar_kind, ("mixed", None), promote_int_float=promote_int_float
            )
        elif isinstance(val, GraphNode):
            node_count += 1
            scalar_kind = _merge_scalar_kind(
                scalar_kind, ("mixed", None), promote_int_float=promote_int_float
            )
        elif isinstance(val, GraphRelationship):
            rel_count += 1
            scalar_kind = _merge_scalar_kind(
                scalar_kind, ("mixed", None), promote_int_float=promote_int_float
            )
        elif isinstance(val, GraphPath):
            path_count += 1
            scalar_kind = _merge_scalar_kind(
                scalar_kind, ("mixed", None), promote_int_float=promote_int_float
            )
        else:
            k = _classify_scalar(val)
            if k is not None:
                scalar_kind = _merge_scalar_kind(
                    scalar_kind, k, promote_int_float=promote_int_float
                )

    if non_null_count == 0:
        if isinstance(hint, PgEmptyTypedHint):
            return _build_empty_typed_column(name, hint.kind, count)
        if isinstance(hint, PgLocalTimeUsHint):
            return _build_empty_typed_column(name, "time_us", count)
        return pa.field(name, pa.string(), nullable=True), pa.array(
            [None] * count, type=pa.string()
        )

    if not force_json_lists and list_count == non_null_count:
        list_depth = _infer_homogeneous_list_depth(values)
        if list_depth is not None:
            return _build_nested_list_column(name, values, list_depth, None)

    if scalar_kind is not None and scalar_kind[0] != "mixed":
        return _build_typed_scalar_column(name, scalar_kind, values, hint)

    return _build_json_column(
        name,
        values,
        meta_type=None,
        node_count=node_count,
        rel_count=rel_count,
        path_count=path_count,
        non_null_count=non_null_count,
    )


def records_to_record_batch(
    raw_records: Sequence[Mapping[str, Any]],
    *,
    columns: Sequence[str] | None = None,
    column_hints: Sequence[ArrowColumnHint | None] | None = None,
) -> pa.RecordBatch:
    """Converts decoded Python records into a canonical ``pyarrow.RecordBatch``."""
    resolved_cols: tuple[str, ...]
    if columns is not None:
        resolved_cols = tuple(str(col) for col in columns)
    else:
        attr_cols = getattr(raw_records, "columns", None)
        if attr_cols is not None:
            resolved_cols = tuple(str(col) for col in attr_cols)
        elif raw_records:
            resolved_cols = tuple(str(k) for k in raw_records[0].keys())
        else:
            resolved_cols = ()

    if not resolved_cols:
        return pa.RecordBatch.from_arrays([], schema=pa.schema([]))

    resolved_hints = (
        column_hints if column_hints is not None else getattr(raw_records, "column_hints", None)
    ) or ()

    fields: list[pa.Field] = []
    arrays: list[pa.Array] = []
    for idx, col_name in enumerate(resolved_cols):
        col_vals = [row.get(col_name) for row in raw_records]
        hint = resolved_hints[idx] if idx < len(resolved_hints) else None
        field, arr = _build_column_values(col_name, col_vals, hint)
        fields.append(field)
        arrays.append(arr)

    return pa.RecordBatch.from_arrays(arrays, schema=pa.schema(fields))


def records_to_arrow(
    raw_records: Sequence[Mapping[str, Any]],
    *,
    columns: Sequence[str] | None = None,
    column_hints: Sequence[ArrowColumnHint | None] | None = None,
) -> pa.Table:
    """Converts decoded Python records into a canonical ``pyarrow.Table``."""
    batch = records_to_record_batch(raw_records, columns=columns, column_hints=column_hints)
    return (
        pa.Table.from_batches([batch])
        if batch.num_rows > 0
        else pa.Table.from_arrays(
            [pa.array([], type=field.type) for field in batch.schema],
            schema=batch.schema,
        )
    )
