"""High-throughput bulk ingestion engine for Voyager OGM.

Provides chunking, batch unrolling (`UNWIND $batch AS row`), and zero-copy Polars / Arrow
DataFrame ingestion into graph nodes and relationships.
"""

from __future__ import annotations

import datetime
import types
import typing
from collections.abc import Iterable, Iterator, Sequence
from dataclasses import dataclass
from dataclasses import field as dataclass_field
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal

import polars as pl

from voyager_ogm._voyager_rs import (
    compile_bulk_create as _rs_compile_bulk_create,
)
from voyager_ogm._voyager_rs import (
    compile_bulk_create_rel as _rs_compile_bulk_create_rel,
)
from voyager_ogm._voyager_rs import (
    compile_bulk_merge_labels as _rs_compile_bulk_merge_labels,
)
from voyager_ogm.errors import VoyagerError
from voyager_ogm.types import serialize_param_value

if TYPE_CHECKING:
    from voyager_ogm.models import Node, Relationship


def chunk_records(
    records: Sequence[dict[str, Any]], batch_size: int = 50_000
) -> Iterator[list[dict[str, Any]]]:
    """Yield successive batch chunks from a sequence of dict records.

    Args:
        records: List or sequence of dictionary records.
        batch_size: Maximum number of records per batch chunk.

    Yields:
        Chunked batch of records as a list of dictionaries.
    """
    total = len(records)
    for offset in range(0, total, batch_size):
        yield list(records[offset : offset + batch_size])


def chunk_dataframe(df: Any, batch_size: int = 50_000) -> Iterator[list[dict[str, Any]]]:
    """Yield successive batch chunks from a Polars / PyArrow / Pandas DataFrame.

    Leverages zero-copy slicing for Polars DataFrames to avoid unnecessary memory copies.

    Args:
        df: Polars DataFrame, LazyFrame, PyArrow Table, or pandas DataFrame.
        batch_size: Maximum number of records per batch chunk.

    Yields:
        Chunked batch of records formatted as list of dictionaries.
    """
    if hasattr(df, "iter_slices") and hasattr(df, "to_dicts"):
        total_rows = len(df)
        for offset in range(0, total_rows, batch_size):
            slice_df = df.slice(offset, batch_size)
            yield slice_df.to_dicts()
        return

    if hasattr(df, "collect"):
        collected = df.collect()
        yield from chunk_dataframe(collected, batch_size=batch_size)
        return

    if hasattr(df, "to_pylist") and hasattr(df, "slice"):
        total_rows = df.num_rows
        for offset in range(0, total_rows, batch_size):
            slice_tbl = df.slice(offset, batch_size)
            yield slice_tbl.to_pylist()
        return

    if hasattr(df, "to_dict") and hasattr(df, "iloc"):
        total_rows = len(df)
        for offset in range(0, total_rows, batch_size):
            slice_df = df.iloc[offset : offset + batch_size]
            # Pandas represents missing scalars as NaN/NaT/pd.NA. Convert them to
            # None so a null cell is an explicit null rather than an opaque value;
            # the column itself still counts as supplied.
            normalized = slice_df.astype(object).where(slice_df.notna(), None)
            yield normalized.to_dict(orient="records")
        return

    if isinstance(df, Sequence):
        yield from chunk_records(df, batch_size=batch_size)
        return

    msg = f"Unsupported data type for chunking: {type(df)}"
    raise TypeError(msg)


def _field_name_maps(fields: dict[str, Any]) -> tuple[dict[str, str], dict[str, str]]:
    """Returns attribute-to-database and database-to-attribute field name maps.

    Args:
        fields: Declared field descriptors keyed by attribute name.

    Returns:
        A pair of mappings. The first maps every attribute name to its database
        property name; the second maps every database property name back to its
        attribute name.
    """
    attr_to_db: dict[str, str] = {}
    db_to_attr: dict[str, str] = {}
    for attr_name, field in fields.items():
        db_name = getattr(field, "name", None) or attr_name
        attr_to_db[attr_name] = db_name
        db_to_attr.setdefault(db_name, attr_name)
    return attr_to_db, db_to_attr


def _annotation_type_name(annotation: Any) -> str:
    """Maps a field annotation to the canonical type name the DDL emitter uses."""
    if isinstance(annotation, str):
        return {
            "str": "STRING",
            "int": "INT64",
            "float": "FLOAT64",
            "bool": "BOOLEAN",
            "bytes": "BYTES",
            "dict": "MAP",
            "list": "LIST<ANY>",
        }.get(annotation.strip().lower(), annotation.strip().upper())
    if annotation is None or annotation is typing.Any or annotation is type(None):
        return "ANY"

    origin = typing.get_origin(annotation)
    args = typing.get_args(annotation)
    if origin is typing.Union or origin is types.UnionType:
        members = [item for item in args if item is not type(None)]
        return _annotation_type_name(members[0]) if len(members) == 1 else "ANY"
    if origin is typing.Annotated:
        return _annotation_type_name(args[0]) if args else "ANY"
    if origin in (list, set, frozenset):
        inner = _annotation_type_name(args[0]) if len(args) == 1 else "ANY"
        return f"LIST<{inner}>"
    if origin is tuple:
        if len(args) == 2 and args[1] is Ellipsis:
            return f"LIST<{_annotation_type_name(args[0])}>"
        return "LIST<ANY>"
    if origin is dict:
        return "MAP"

    if annotation is str:
        return "STRING"
    if annotation is bool:
        return "BOOLEAN"
    if annotation is int:
        return "INT64"
    if annotation is float:
        return "FLOAT64"
    if annotation is datetime.datetime:
        return "DATETIME"
    if annotation is datetime.date:
        return "DATE"
    if annotation is datetime.time:
        return "TIME"
    if annotation is datetime.timedelta:
        return "DURATION"
    if annotation in (bytes, bytearray):
        return "BYTES"

    name = getattr(annotation, "__name__", None)
    return name.strip().upper() if isinstance(name, str) else "ANY"


def _duckdb_sql_type(type_name: str) -> str:
    """Maps a canonical field type to the DuckDB column type the DDL emitter uses."""
    upper = type_name.strip().upper()
    if upper.startswith("LIST<") and upper.endswith(">"):
        inner = upper[5:-1]
        if inner == "MAP" or inner.startswith("LIST<") or inner == "ANY":
            return "JSON" if inner != "ANY" else "VARCHAR[]"
        return f"{_duckdb_sql_type(inner)}[]"

    fixed = {
        "STRING": "VARCHAR",
        "ANY": "VARCHAR",
        "INT64": "BIGINT",
        "FLOAT64": "DOUBLE PRECISION",
        "BOOLEAN": "BOOLEAN",
        "DATETIME": "TIMESTAMPTZ",
        "DATE": "DATE",
        "TIME": "TIME",
        "DURATION": "INTERVAL",
        "BYTES": "BLOB",
        "MAP": "JSON",
        "POINT": "VARCHAR",
    }
    if upper in fixed:
        return fixed[upper]

    custom = {
        "STR": "VARCHAR",
        "TEXT": "VARCHAR",
        "VARCHAR": "VARCHAR",
        "INT": "BIGINT",
        "INTEGER": "BIGINT",
        "BIGINT": "BIGINT",
        "INT8": "BIGINT",
        "SMALLINT": "INTEGER",
        "INT2": "INTEGER",
        "INT4": "INTEGER",
        "FLOAT": "DOUBLE PRECISION",
        "DOUBLE": "DOUBLE PRECISION",
        "REAL": "DOUBLE PRECISION",
        "FLOAT8": "DOUBLE PRECISION",
        "FLOAT4": "REAL",
        "BOOL": "BOOLEAN",
        "TIMESTAMP": "TIMESTAMPTZ",
        "TIMESTAMPTZ": "TIMESTAMPTZ",
        "TIMETZ": "TIME",
        "INTERVAL": "INTERVAL",
        "DECIMAL": "NUMERIC",
        "NUMERIC": "NUMERIC",
        "BYTEA": "BLOB",
        "BLOB": "BLOB",
        "JSON": "JSON",
        "JSONB": "JSON",
        "DICT": "JSON",
        "ARRAY": "VARCHAR[]",
        "LIST": "VARCHAR[]",
        "VECTOR": "FLOAT[]",
    }
    return custom.get(upper, "VARCHAR")


def _duckdb_column_types(fields: dict[str, Any]) -> dict[str, str]:
    """Returns DuckDB column types for a model's declared fields, keyed by property name."""
    column_types: dict[str, str] = {}
    for attr_name, field_desc in fields.items():
        property_name = getattr(field_desc, "name", None) or attr_name
        column_types[str(property_name)] = _duckdb_sql_type(
            _annotation_type_name(getattr(field_desc, "type_annotation", None))
        )
    return column_types


def _normalise_record_keys(
    record: dict[str, Any],
    attr_to_db: dict[str, str],
    db_to_attr: dict[str, str],
) -> dict[str, Any]:
    """Keys a bulk input record by model attribute name.

    A row may name a field by its Python attribute or by its database property
    name (``Field(name=...)``); both become the attribute name so defaults and
    per-record bookkeeping see one canonical key. Supplying both names for the
    same field is ambiguous and raises ``INVALID_INPUT``.

    Args:
        record: One caller-supplied input row.
        attr_to_db: Attribute-to-database property map.
        db_to_attr: Database-to-attribute property map.

    Returns:
        A new record whose known field keys are attribute names.
    """
    normalised: dict[str, Any] = {}
    sources: dict[str, str] = {}
    for key, value in record.items():
        if key in attr_to_db:
            attr = key
        elif key in db_to_attr:
            attr = db_to_attr[key]
        else:
            attr = key
        previous = sources.get(attr)
        if previous is not None and previous != key:
            db_name = attr_to_db.get(attr, attr)
            raise VoyagerError(
                f"Bulk input row supplies both '{previous}' and '{key}' for field "
                f"'{attr}' (database name '{db_name}'). Use the attribute name or "
                "the database name, not both.",
                code="INVALID_INPUT",
            )
        sources[attr] = key
        normalised[attr] = value
    return normalised


def _records_to_database_names(
    batches: list[list[dict[str, Any]]],
    attr_to_db: dict[str, str],
) -> list[list[dict[str, Any]]]:
    """Returns batches whose known field keys use database property names."""
    if not attr_to_db:
        return batches
    return [
        [{attr_to_db.get(key, key): value for key, value in record.items()} for record in chunk]
        for chunk in batches
    ]


def _normalise_key_field(
    key_field: str,
    attr_to_db: dict[str, str],
    db_to_attr: dict[str, str],
) -> tuple[str, str]:
    """Resolves a key field given by either its attribute or database name.

    Args:
        key_field: Caller-supplied key property name.
        attr_to_db: Attribute-to-database property map.
        db_to_attr: Database-to-attribute property map.

    Returns:
        The key as an attribute name plus the key as a database property name.
    """
    if key_field in db_to_attr:
        return db_to_attr[key_field], key_field
    if key_field in attr_to_db:
        return key_field, attr_to_db[key_field]
    return key_field, key_field


def _prepare_batch_records(
    raw_batches: Iterable[list[dict[str, Any]]],
    fields: dict[str, Any],
    defaulted_fields: Sequence[set[str]] | None = None,
    rename_fields: dict[str, Any] | None = None,
) -> list[list[tuple[dict[str, Any], frozenset[str]]]]:
    """Materialises serialized records with defaults and per-record create-only fields.

    Records are copied before defaults are applied so caller-owned dictionaries
    are never mutated. Input keys may use either the Python attribute name or the
    database property name of a field; they are keyed by attribute name here so
    defaults and create-only bookkeeping share one vocabulary. Plan builders map
    the finished records back to database property names before execution.
    Defaults are applied through the same model-level helper used by instance
    construction, keeping one source of truth.

    A ``None`` default is a real default (#333), but graph engines remove a
    property when it is assigned null, so a value that came only from a ``None``
    default is dropped from the record and the create-only set instead of being
    sent as an explicit null. A caller-supplied ``None`` is still explicit and
    keeps its existing write behaviour.

    Args:
        raw_batches: Chunked input records.
        fields: Declared field descriptors that receive defaults.
        defaulted_fields: Optional per-record sets naming values that were
            already filled from a default (for example, by an entity instance).
        rename_fields: Field descriptors used to recognise both names for an
            input key. Defaults to ``fields``; merge plans pass every model
            field so the key field is recognised even though it receives no
            default.

    Returns:
        One list per input chunk. Each entry pairs the serialized record with
        the set of fields that came from a default for that record only.
    """
    from voyager_ogm.models import _apply_field_defaults

    rename_fields = fields if rename_fields is None else rename_fields
    attr_to_db, db_to_attr = _field_name_maps(rename_fields)
    markers = iter(defaulted_fields) if defaulted_fields is not None else None
    prepared: list[list[tuple[dict[str, Any], frozenset[str]]]] = []
    for chunk in raw_batches:
        batch: list[tuple[dict[str, Any], frozenset[str]]] = []
        for record in chunk:
            enriched = (
                _normalise_record_keys(dict(record), attr_to_db, db_to_attr)
                if rename_fields
                else dict(record)
            )
            filled = _apply_field_defaults(enriched, fields) if fields else set()
            marker = next(markers, None) if markers is not None else None
            create_only = set(filled)
            if marker:
                create_only.update(
                    db_to_attr.get(k, k) for k in marker if db_to_attr.get(k, k) in enriched
                )
            for name in list(create_only):
                if enriched.get(name) is None:
                    del enriched[name]
                    create_only.discard(name)
            batch.append((serialize_param_value(enriched), frozenset(create_only)))
        prepared.append(batch)
    return prepared


def _prepare_batches(
    raw_batches: Iterable[list[dict[str, Any]]],
    fields: dict[str, Any],
    defaulted_fields: Sequence[set[str]] | None = None,
    rename_fields: dict[str, Any] | None = None,
) -> list[list[dict[str, Any]]]:
    """Materialises serialized batches, filling declared field defaults.

    Args:
        raw_batches: Chunked input records.
        fields: Declared field descriptors that receive defaults.
        defaulted_fields: Optional per-record sets naming values that were
            already filled from a default (for example, by an entity instance).
        rename_fields: Field descriptors used to recognise both names for an
            input key. Defaults to ``fields``.

    Returns:
        The serialized batches, keyed by attribute name, preserving the input
        chunk boundaries.
    """
    return [
        [record for record, _ in chunk]
        for chunk in _prepare_batch_records(
            raw_batches, fields, defaulted_fields, rename_fields=rename_fields
        )
    ]


def _bulk_create_properties(
    fields: dict[str, Any],
    batches: list[list[dict[str, Any]]],
) -> list[str]:
    """Returns the properties to assign on a bulk CREATE statement.

    Every declared property is kept, matching the previous behaviour, except a
    field whose declared default is ``None`` when no record supplies a concrete
    value. Such a value means "absent" rather than an explicit null (#333), so
    omitting it leaves the statement and parameters smaller.

    Args:
        fields: Declared field descriptors keyed by attribute name.
        batches: Prepared records after defaults were applied.

    Returns:
        Property names in declaration order.
    """
    properties = list(fields.keys())
    for name in list(properties):
        field = fields.get(name)
        if field is None or not field.has_default or field.default_factory is not None:
            continue
        if field.default is not None:
            continue
        if any(record.get(name) is not None for batch in batches for record in batch):
            continue
        properties.remove(name)
    return properties


def _prune_bulk_create_records(
    batches: list[list[dict[str, Any]]],
    fields: dict[str, Any],
    properties: list[str],
) -> None:
    """Removes declared fields that the bulk CREATE statement will not assign.

    This is the ``None``-default case from :func:`_bulk_create_properties`; the
    values would otherwise sit unused in every batch parameter.
    """
    assigned = set(properties)
    for name in fields:
        if name in assigned:
            continue
        for chunk in batches:
            for record in chunk:
                record.pop(name, None)


@dataclass
class BulkIngestionBatch:
    """Represents a single executable batch chunk within a bulk ingestion plan."""

    batch_index: int
    statement: str
    parameters: dict[str, Any]
    record_count: int


@dataclass
class BulkIngestionPlan:
    """Execution plan for high-throughput bulk ingestion transactions.

    Attributes:
        statement: The parameterized bulk query statement. For plans whose
            records require more than one statement (for example, a merge batch
            mixing explicit and default-derived values), this is the statement
            of the first executable batch.
        total_records: Total number of rows/records to ingest.
        batch_size: Chunk size per batch transaction.
        dialect: Target query dialect string ('cypher', 'iso_gql').
        batches_data: Pre-sliced list of record chunks.
        batch_statements: Optional statement per batch entry. Executors must
            use the statement carried by each iterated batch so grouped plans
            run the statement that matches their rows.
    """

    statement: str
    total_records: int
    batch_size: int
    dialect: str
    batches_data: list[list[dict[str, Any]]]
    batch_statements: list[str] | None = None
    column_types: dict[str, str] = dataclass_field(default_factory=dict)

    def __iter__(self) -> Iterator[BulkIngestionBatch]:
        """Iterates over executable batch descriptors."""
        for idx, chunk in enumerate(self.batches_data):
            statement = (
                self.batch_statements[idx] if self.batch_statements is not None else self.statement
            )
            yield BulkIngestionBatch(
                batch_index=idx,
                statement=statement,
                parameters={"batch": [serialize_param_value(r) for r in chunk]},
                record_count=len(chunk),
            )

    def __len__(self) -> int:
        """Returns the total number of batches in this plan."""
        return len(self.batches_data)

    @property
    def num_batches(self) -> int:
        """Returns the total number of batches in this plan."""
        return len(self.batches_data)

    @property
    def batches(self) -> list[BulkIngestionBatch]:
        """Returns the list of executable batch descriptors."""
        return list(self)


def create_bulk_create_plan(
    model: type[Node],
    data: list[dict[str, Any]] | pl.DataFrame | Any,
    batch_size: int = 50_000,
    dialect: str = "cypher",
    graph_name: str | None = None,
) -> BulkIngestionPlan:
    """Creates a bulk creation execution plan.

    Every label declared in ``model.__labels__`` is written, in declaration order.

    Args:
        model: The Voyager OGM Node class.
        data: Records or DataFrame to ingest.
        batch_size: Number of entities per batch transaction.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.

    Returns:
        The generated execution plan with chunked parameter batches.
    """
    labels = list(getattr(model, "__labels__", [model.__name__]) or [model.__name__])
    if not labels:
        labels = [model.__name__]
    fields = getattr(model, "_schema_fields", getattr(model, "__fields__", {}))
    attr_to_db, _ = _field_name_maps(fields)

    raw_batches = list(chunk_dataframe(data, batch_size=batch_size))
    batches = _prepare_batches(raw_batches, fields)
    total_records = sum(len(b) for b in batches)

    properties = _bulk_create_properties(fields, batches) if fields else []
    if not properties and batches and batches[0]:
        properties = list(batches[0][0].keys())
    _prune_bulk_create_records(batches, fields, properties)
    properties = [attr_to_db.get(name, name) for name in properties]

    compiled = _rs_compile_bulk_create(
        labels=labels,
        properties=properties,
        batch_param="batch",
        row_alias="row",
        dialect=dialect,
        graph_name=graph_name,
    )
    statement = compiled["statement"]

    primary_key = next(
        (
            attr_to_db.get(attr_name, attr_name)
            for attr_name, field in fields.items()
            if getattr(field, "primary_key", False)
        ),
        None,
    )
    if primary_key is None:
        primary_key = next(
            (
                db_name
                for attr_name, db_name in attr_to_db.items()
                if attr_name == "id" or db_name == "id"
            ),
            None,
        )
    plan = BulkIngestionPlan(
        statement=statement,
        total_records=total_records,
        batch_size=batch_size,
        dialect=dialect,
        batches_data=_records_to_database_names(batches, attr_to_db),
        batch_statements=[statement] * len(batches),
        column_types=_duckdb_column_types(fields),
    )
    if primary_key is not None:
        plan.__dict__["_duckdb_primary_key"] = primary_key
    return plan


def create_bulk_merge_plan(
    model: type[Node],
    key_field: str,
    data: list[dict[str, Any]] | pl.DataFrame | Any,
    batch_size: int = 50_000,
    dialect: str = "cypher",
    graph_name: str | None = None,
    defaulted_fields: Sequence[set[str]] | None = None,
) -> BulkIngestionPlan:
    """Creates an idempotent bulk upsert (MERGE) execution plan.

    The MERGE anchors on the storage label (``model.__labels__[0]``). Any remaining
    declared labels are added in ``ON CREATE SET`` only, so merging an existing
    single-label node never relabels it.

    Only properties a record actually supplies are written to ``ON CREATE SET``
    and ``ON MATCH SET``, so merging a partial row preserves properties the row
    omits. A property present in a record with the value ``None`` is supplied
    explicitly and therefore clears the stored property. A value that came only
    from a declared ``None`` default is not supplied at all: it is not part of
    the MERGE key and is not written on either path (#333), because a graph
    database removes a property assigned null.

    Fields that were filled from a declared default are create-only: they are
    assigned in ``ON CREATE SET`` and never in ``ON MATCH SET``, so an existing
    node keeps its stored value. A default-filled field is still a supplied
    property for the row that defaulted it, unless the default is ``None``.

    Records are grouped by both their supplied property names (excluding
    ``key_field``) and their default-filled property names, so one record
    defaulting a field cannot change how another record with a different
    property set is compiled. Groups keep first-appearance order, rows keep
    their input order inside a group, and each group is chunked independently
    by ``batch_size``.

    DataFrame inputs (Polars, PyArrow, or pandas) cannot express per-row
    absence: every column present in the frame counts as supplied for every row,
    so a null cell clears that property. Columns absent from the frame are not
    written.

    Args:
        model: The Voyager OGM Node class.
        key_field: The unique identifier field name to match on, given by Python
            attribute name or database property name.
        data: Records or DataFrame to upsert. Record keys may use either the
            Python attribute name or the database property name of a field.
        batch_size: Number of entities per batch transaction within each group.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.
        defaulted_fields: Optional per-record sets naming values that were
            already filled from a declared default.

    Returns:
        The generated execution plan with chunked parameter batches. Each batch
        carries the statement compiled for its group's create-only fields.
    """
    labels = list(getattr(model, "__labels__", [model.__name__]) or [model.__name__])
    if not labels:
        labels = [model.__name__]
    label = labels[0]
    extra_labels = labels[1:]
    fields = getattr(model, "_schema_fields", getattr(model, "__fields__", {}))
    attr_to_db, db_to_attr = _field_name_maps(fields)
    key_attr, key_db = _normalise_key_field(key_field, attr_to_db, db_to_attr)
    merge_fields = {k: v for k, v in fields.items() if k != key_attr}
    merge_field_names = frozenset(merge_fields)

    raw_batches = list(chunk_dataframe(data, batch_size=batch_size))
    prepared = [
        (record, create_only & merge_field_names)
        for chunk in _prepare_batch_records(
            raw_batches, merge_fields, defaulted_fields, rename_fields=fields
        )
        for record, create_only in chunk
    ]

    if merge_field_names:
        known_names = merge_field_names
    else:
        known_names = frozenset(
            name for record, _ in prepared for name in record if name != key_attr
        )

    grouped: dict[tuple[frozenset[str], frozenset[str]], list[dict[str, Any]]] = {}
    for record, create_only in prepared:
        supplied = frozenset(name for name in record if name != key_attr and name in known_names)
        defaulted = frozenset(create_only & supplied)
        grouped.setdefault((supplied, defaulted), []).append(record)

    batches: list[list[dict[str, Any]]] = []
    batch_statements: list[str] = []
    for (supplied, defaulted), records in grouped.items():
        if merge_field_names:
            ordered = [name for name in merge_fields if name in supplied]
        else:
            ordered = [name for name in records[0] if name != key_attr and name in supplied]
        properties = [attr_to_db.get(name, name) for name in ordered if name not in defaulted]
        create_only_properties = [
            attr_to_db.get(name, name) for name in ordered if name in defaulted
        ]

        compiled = _rs_compile_bulk_merge_labels(
            label=label,
            key_property=key_db,
            properties=properties,
            create_only_properties=create_only_properties,
            extra_labels=extra_labels,
            dialect=dialect,
            graph_name=graph_name,
        )
        for chunk in chunk_records(records, batch_size=batch_size):
            batches.append(chunk)
            batch_statements.append(compiled["statement"])

    total_records = sum(len(b) for b in batches)

    if batch_statements:
        first_statement = batch_statements[0]
    else:
        compiled = _rs_compile_bulk_merge_labels(
            label=label,
            key_property=key_db,
            properties=[attr_to_db.get(name, name) for name in merge_fields],
            create_only_properties=[],
            extra_labels=extra_labels,
            dialect=dialect,
            graph_name=graph_name,
        )
        first_statement = compiled["statement"]

    plan = BulkIngestionPlan(
        statement=first_statement,
        total_records=total_records,
        batch_size=batch_size,
        dialect=dialect,
        batches_data=_records_to_database_names(batches, attr_to_db),
        batch_statements=batch_statements,
        column_types=_duckdb_column_types(fields),
    )
    plan.__dict__["_duckdb_primary_key"] = key_db
    return plan


def create_bulk_create_rel_plan(
    rel_model: type[Relationship] | str,
    data: list[dict[str, Any]] | pl.DataFrame | Any,
    from_label: str,
    from_key: str,
    to_label: str,
    to_key: str,
    batch_size: int = 50_000,
    dialect: str = "cypher",
    properties: list[str] | None = None,
    graph_name: str | None = None,
) -> BulkIngestionPlan:
    """Creates a bulk relationship ingestion execution plan.

    Args:
        rel_model: The relationship model class or relationship type string (e.g. "KNOWS").
        data: Records containing `from_<from_key>`, `to_<to_key>`, and edge properties.
        from_label: Source node label.
        from_key: Source node matching property name (e.g. "id").
        to_label: Target node label.
        to_key: Target node matching property name (e.g. "id").
        batch_size: Number of edges per batch transaction.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        properties: Explicit list of edge properties to set, or None to infer.
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.

    Returns:
        The generated execution plan.
    """
    if isinstance(rel_model, str):
        rel_type = rel_model
    else:
        rel_type = getattr(
            rel_model,
            "__type__",
            getattr(rel_model, "__rel_type__", rel_model.__name__.upper()),
        )

    expected_from = f"from_{from_key}"
    expected_to = f"to_{to_key}"

    rel_fields = (
        getattr(rel_model, "_schema_fields", getattr(rel_model, "__fields__", {}))
        if not isinstance(rel_model, str)
        else {}
    )
    attr_to_db, _ = _field_name_maps(rel_fields)

    raw_batches = list(chunk_dataframe(data, batch_size=batch_size))
    batches = _prepare_batches(raw_batches, rel_fields)
    total_records = sum(len(b) for b in batches)

    if batches and batches[0]:
        first_record = batches[0][0]
        missing = [k for k in (expected_from, expected_to) if k not in first_record]
        if missing:
            raise ValueError(
                f"Bulk relationship data records are missing required endpoint key(s): {missing}. "
                f"Expected record keys to include '{expected_from}' and '{expected_to}' based on "
                f"from_key='{from_key}' and to_key='{to_key}'."
            )

    if properties is not None:
        props = [attr_to_db.get(name, name) for name in properties]
    elif isinstance(rel_model, str):
        if batches and batches[0]:
            skip_keys = {expected_from, expected_to}
            props = [attr_to_db.get(k, k) for k in batches[0][0].keys() if k not in skip_keys]
        else:
            props = []
    else:
        fields = rel_fields
        props = _bulk_create_properties(fields, batches) if fields else []
        if not props and batches and batches[0]:
            skip_keys = {expected_from, expected_to}
            props = [k for k in batches[0][0].keys() if k not in skip_keys]
        _prune_bulk_create_records(batches, fields, props)
        props = [attr_to_db.get(name, name) for name in props]

    compiled = _rs_compile_bulk_create_rel(
        rel_type=rel_type,
        from_label=from_label,
        from_key=from_key,
        to_label=to_label,
        to_key=to_key,
        properties=props,
        batch_param="batch",
        row_alias="row",
        dialect=dialect,
        graph_name=graph_name,
    )
    statement = compiled["statement"]

    return BulkIngestionPlan(
        statement=statement,
        total_records=total_records,
        batch_size=batch_size,
        dialect=dialect,
        batches_data=_records_to_database_names(batches, attr_to_db),
        batch_statements=[statement] * len(batches),
    )


def create_parquet_ingest_plan(
    model: type[Node],
    source: str | Path | Sequence[str] | Sequence[Path],
    mode: Literal["create", "upsert"] = "create",
    key_field: str = "id",
    batch_size: int = 50_000,
    dialect: str = "cypher",
    storage_options: dict[str, Any] | None = None,
    graph_name: str | None = None,
    **kwargs: Any,
) -> BulkIngestionPlan:
    """Creates a bulk ingestion plan from local or cloud Parquet file sources.

    Args:
        model: Target Node model class.
        source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
        mode: Ingestion mode ("create" for CREATE, "upsert" for MERGE).
        key_field: Unique matching property for upsert mode (default: "id").
        batch_size: Number of records per batch transaction.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        storage_options: Multi-cloud credentials and filesystem options passed to Polars.
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.
        **kwargs: Extra arguments forwarded to `pl.scan_parquet`.

    Returns:
        BulkIngestionPlan containing chunked parameter batches.
    """
    scan_source: Any = (
        [str(s) if isinstance(s, Path) else s for s in source]
        if isinstance(source, (list, tuple))
        else (str(source) if isinstance(source, Path) else source)
    )

    scan_kwargs = dict(kwargs)
    if storage_options is not None:
        scan_kwargs["storage_options"] = storage_options

    lazy_df = pl.scan_parquet(scan_source, **scan_kwargs)
    if mode == "create":
        return create_bulk_create_plan(
            model, lazy_df, batch_size=batch_size, dialect=dialect, graph_name=graph_name
        )
    elif mode == "upsert":
        return create_bulk_merge_plan(
            model,
            key_field=key_field,
            data=lazy_df,
            batch_size=batch_size,
            dialect=dialect,
            graph_name=graph_name,
        )
    else:
        raise ValueError(
            f"Unsupported ingestion mode: '{mode}'. Supported modes are 'create' and 'upsert'."
        )


def create_csv_ingest_plan(
    model: type[Node],
    source: str | Path | Sequence[str] | Sequence[Path],
    mode: Literal["create", "upsert"] = "create",
    key_field: str = "id",
    batch_size: int = 50_000,
    dialect: str = "cypher",
    storage_options: dict[str, Any] | None = None,
    graph_name: str | None = None,
    **kwargs: Any,
) -> BulkIngestionPlan:
    """Creates a bulk ingestion plan from local or cloud CSV file sources.

    Note:
        CSV schemas are inferred from a row sample (default 100 rows in Polars);
        for production loads with string IDs (e.g. leading zeros), all-null
        leading columns, or specific formats, pass explicit `dtypes` or
        `infer_schema_length` (e.g. `infer_schema_length=None`) via `**kwargs`.

    Args:
        model: Target Node model class.
        source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
        mode: Ingestion mode ("create" for CREATE, "upsert" for MERGE).
        key_field: Unique matching property for upsert mode (default: "id").
        batch_size: Number of records per batch transaction.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        storage_options: Multi-cloud credentials and filesystem options passed to Polars.
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.
        **kwargs: Extra arguments forwarded to `pl.scan_csv`.

    Returns:
        BulkIngestionPlan containing chunked parameter batches.
    """
    scan_source: Any = (
        [str(s) if isinstance(s, Path) else s for s in source]
        if isinstance(source, (list, tuple))
        else (str(source) if isinstance(source, Path) else source)
    )

    scan_kwargs = dict(kwargs)
    if storage_options is not None:
        scan_kwargs["storage_options"] = storage_options

    lazy_df = pl.scan_csv(scan_source, **scan_kwargs)
    if mode == "create":
        return create_bulk_create_plan(
            model, lazy_df, batch_size=batch_size, dialect=dialect, graph_name=graph_name
        )
    elif mode == "upsert":
        return create_bulk_merge_plan(
            model,
            key_field=key_field,
            data=lazy_df,
            batch_size=batch_size,
            dialect=dialect,
            graph_name=graph_name,
        )
    else:
        raise ValueError(
            f"Unsupported ingestion mode: '{mode}'. Supported modes are 'create' and 'upsert'."
        )


def create_parquet_rel_ingest_plan(
    rel_model: type[Relationship] | str,
    source: str | Path | Sequence[str] | Sequence[Path],
    from_label: str,
    from_key: str,
    to_label: str,
    to_key: str,
    batch_size: int = 50_000,
    dialect: str = "cypher",
    properties: list[str] | None = None,
    from_source_field: str | None = None,
    to_source_field: str | None = None,
    storage_options: dict[str, Any] | None = None,
    graph_name: str | None = None,
    **kwargs: Any,
) -> BulkIngestionPlan:
    """Creates a bulk relationship ingestion plan from local or cloud Parquet file sources.

    Args:
        rel_model: Target Relationship model class or relationship type string (e.g. "KNOWS").
        source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
        from_label: Source node label.
        from_key: Source node matching property name (e.g. "id").
        to_label: Target node label.
        to_key: Target node matching property name (e.g. "id").
        batch_size: Number of edges per batch transaction.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        properties: Explicit list of edge properties to set, or None to infer.
        from_source_field: Optional column name in file to map to `from_<from_key>`.
        to_source_field: Optional column name in file to map to `to_<to_key>`.
        storage_options: Multi-cloud credentials and filesystem options passed to Polars.
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.
        **kwargs: Extra arguments forwarded to `pl.scan_parquet`.

    Returns:
        BulkIngestionPlan containing chunked parameter batches.
    """
    scan_source: Any = (
        [str(s) if isinstance(s, Path) else s for s in source]
        if isinstance(source, (list, tuple))
        else (str(source) if isinstance(source, Path) else source)
    )

    scan_kwargs = dict(kwargs)
    if storage_options is not None:
        scan_kwargs["storage_options"] = storage_options

    lazy_df = pl.scan_parquet(scan_source, **scan_kwargs)

    rename_map = {}
    expected_from = f"from_{from_key}"
    expected_to = f"to_{to_key}"
    if from_source_field and from_source_field != expected_from:
        rename_map[from_source_field] = expected_from
    if to_source_field and to_source_field != expected_to:
        rename_map[to_source_field] = expected_to
    if rename_map:
        lazy_df = lazy_df.rename(rename_map)

    return create_bulk_create_rel_plan(
        rel_model=rel_model,
        data=lazy_df,
        from_label=from_label,
        from_key=from_key,
        to_label=to_label,
        to_key=to_key,
        batch_size=batch_size,
        dialect=dialect,
        properties=properties,
        graph_name=graph_name,
    )


def create_csv_rel_ingest_plan(
    rel_model: type[Relationship] | str,
    source: str | Path | Sequence[str] | Sequence[Path],
    from_label: str,
    from_key: str,
    to_label: str,
    to_key: str,
    batch_size: int = 50_000,
    dialect: str = "cypher",
    properties: list[str] | None = None,
    from_source_field: str | None = None,
    to_source_field: str | None = None,
    storage_options: dict[str, Any] | None = None,
    graph_name: str | None = None,
    **kwargs: Any,
) -> BulkIngestionPlan:
    """Creates a bulk relationship ingestion plan from local or cloud CSV file sources.

    Note:
        CSV schemas are inferred from a row sample (default 100 rows in Polars);
        for production loads with string IDs (e.g. leading zeros), all-null
        leading columns, or specific formats, pass explicit `dtypes` or
        `infer_schema_length` (e.g. `infer_schema_length=None`) via `**kwargs`.

    Args:
        rel_model: Target Relationship model class or relationship type string (e.g. "KNOWS").
        source: Local file path, glob pattern, or cloud URI (s3://, az://, gs://).
        from_label: Source node label.
        from_key: Source node matching property name (e.g. "id").
        to_label: Target node label.
        to_key: Target node matching property name (e.g. "id").
        batch_size: Number of edges per batch transaction.
        dialect: Target graph query dialect ('cypher', 'iso_gql').
        properties: Explicit list of edge properties to set, or None to infer.
        from_source_field: Optional column name in file to map to `from_<from_key>`.
        to_source_field: Optional column name in file to map to `to_<to_key>`.
        storage_options: Multi-cloud credentials and filesystem options passed to Polars.
        graph_name: Optional graph name for Apache AGE or SQL:2023 PGQ.
        **kwargs: Extra arguments forwarded to `pl.scan_csv`.

    Returns:
        BulkIngestionPlan containing chunked parameter batches.
    """
    scan_source: Any = (
        [str(s) if isinstance(s, Path) else s for s in source]
        if isinstance(source, (list, tuple))
        else (str(source) if isinstance(source, Path) else source)
    )

    scan_kwargs = dict(kwargs)
    if storage_options is not None:
        scan_kwargs["storage_options"] = storage_options

    lazy_df = pl.scan_csv(scan_source, **scan_kwargs)

    rename_map = {}
    expected_from = f"from_{from_key}"
    expected_to = f"to_{to_key}"
    if from_source_field and from_source_field != expected_from:
        rename_map[from_source_field] = expected_from
    if to_source_field and to_source_field != expected_to:
        rename_map[to_source_field] = expected_to
    if rename_map:
        lazy_df = lazy_df.rename(rename_map)

    return create_bulk_create_rel_plan(
        rel_model=rel_model,
        data=lazy_df,
        from_label=from_label,
        from_key=from_key,
        to_label=to_label,
        to_key=to_key,
        batch_size=batch_size,
        dialect=dialect,
        properties=properties,
        graph_name=graph_name,
    )


def ingest_parquet(
    session: Any,
    source: str | Path | Sequence[str] | Sequence[Path],
    model: type[Node],
    mode: Literal["create", "upsert"] = "create",
    key_field: str = "id",
    batch_size: int = 50_000,
    storage_options: dict[str, Any] | None = None,
    **kwargs: Any,
) -> Any:
    """Ingests nodes directly from local or cloud Parquet files into a session.

    Note:
        The canonical entry point is `session.ingest_parquet(...)`. This function
        is a functional convenience wrapper matching the GQLAlchemy loader idiom.
    """
    return session.ingest_parquet(
        source=source,
        model=model,
        mode=mode,
        key_field=key_field,
        batch_size=batch_size,
        storage_options=storage_options,
        **kwargs,
    )


def ingest_csv(
    session: Any,
    source: str | Path | Sequence[str] | Sequence[Path],
    model: type[Node],
    mode: Literal["create", "upsert"] = "create",
    key_field: str = "id",
    batch_size: int = 50_000,
    storage_options: dict[str, Any] | None = None,
    **kwargs: Any,
) -> Any:
    """Ingests nodes directly from local or cloud CSV files into a session.

    Note:
        The canonical entry point is `session.ingest_csv(...)`. This function
        is a functional convenience wrapper matching the GQLAlchemy loader idiom.
        CSV schemas are inferred from a row sample; for production loads pass
        explicit `dtypes` or `infer_schema_length` via `**kwargs`.
    """
    return session.ingest_csv(
        source=source,
        model=model,
        mode=mode,
        key_field=key_field,
        batch_size=batch_size,
        storage_options=storage_options,
        **kwargs,
    )


def ingest_parquet_relationships(
    session: Any,
    source: str | Path | Sequence[str] | Sequence[Path],
    rel_model: type[Relationship] | str,
    from_label: str,
    from_key: str,
    to_label: str,
    to_key: str,
    batch_size: int = 50_000,
    properties: list[str] | None = None,
    from_source_field: str | None = None,
    to_source_field: str | None = None,
    storage_options: dict[str, Any] | None = None,
    **kwargs: Any,
) -> Any:
    """Ingests relationships directly from local or cloud Parquet files into a session.

    Note:
        The canonical entry point is `session.ingest_parquet_relationships(...)`.
        This function is a functional convenience wrapper matching the GQLAlchemy loader idiom.
    """
    return session.ingest_parquet_relationships(
        source=source,
        rel_model=rel_model,
        from_label=from_label,
        from_key=from_key,
        to_label=to_label,
        to_key=to_key,
        batch_size=batch_size,
        properties=properties,
        from_source_field=from_source_field,
        to_source_field=to_source_field,
        storage_options=storage_options,
        **kwargs,
    )


def ingest_csv_relationships(
    session: Any,
    source: str | Path | Sequence[str] | Sequence[Path],
    rel_model: type[Relationship] | str,
    from_label: str,
    from_key: str,
    to_label: str,
    to_key: str,
    batch_size: int = 50_000,
    properties: list[str] | None = None,
    from_source_field: str | None = None,
    to_source_field: str | None = None,
    storage_options: dict[str, Any] | None = None,
    **kwargs: Any,
) -> Any:
    """Ingests relationships directly from local or cloud CSV files into a session.

    Note:
        The canonical entry point is `session.ingest_csv_relationships(...)`.
        This function is a functional convenience wrapper matching the GQLAlchemy loader idiom.
        CSV schemas are inferred from a row sample; for production loads pass
        explicit `dtypes` or `infer_schema_length` via `**kwargs`.
    """
    return session.ingest_csv_relationships(
        source=source,
        rel_model=rel_model,
        from_label=from_label,
        from_key=from_key,
        to_label=to_label,
        to_key=to_key,
        batch_size=batch_size,
        properties=properties,
        from_source_field=from_source_field,
        to_source_field=to_source_field,
        storage_options=storage_options,
        **kwargs,
    )
