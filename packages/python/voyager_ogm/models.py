"""Voyager OGM High-Level Graph Entity Models, Decorators & Type Annotations.

Provides declarative schema modeling for Graph Nodes and Relationships with
automatic descriptor binding, base class injection, and type reflection.
"""

from __future__ import annotations

import builtins
import copy
import datetime
import difflib
import inspect
import logging
import math
import re
import sys
import threading
import types
import typing
import warnings
import weakref
from collections import defaultdict
from collections.abc import Callable, Mapping, Sequence
from collections.abc import Set as AbstractSet
from typing import (
    TYPE_CHECKING,
    Any,
    ClassVar,
    Generic,
    Self,
    TypeVar,
    cast,
    dataclass_transform,
    overload,
)

from voyager_ogm.entities import GraphNode, GraphRelationship
from voyager_ogm.errors import (
    FieldConstraintError,
    SchemaValidationError,  # noqa: F401 - re-exported from voyager_ogm.models
    VoyagerError,
    VoyagerSchemaWarning,
    emit_warning,
)
from voyager_ogm.expressions import (
    AggregationExpr,
    BinaryExpr,
    Expression,
    FunctionExpr,
    MapProjectionExpr,
    PropExpr,
    _ExpressionBase,
    _MapValue,
    _validate_utf8_string,
    to_expression,
)
from voyager_ogm.relationships import (
    RelationshipDescriptor,
    RelationshipFrom,  # noqa: F401 - re-exported from voyager_ogm.models
    RelationshipTo,  # noqa: F401 - re-exported from voyager_ogm.models
    _LoadedRelationshipEntry,
    collect_relationship_descriptors,
    register_model_class,
)
from voyager_ogm.types import (
    Point,
    _hydrate_date,
    _hydrate_datetime,
    _hydrate_time,
    _hydrate_timedelta,
    serialize_param_value,
)

try:
    from voyager_ogm._voyager_rs import NativeSchemaRegistry
except ImportError:
    NativeSchemaRegistry = None  # type: ignore[assignment, misc]

logger = logging.getLogger("voyager_ogm")

_T = TypeVar("_T")
_M = TypeVar("_M")

# Distinguishes an annotated attribute that is absent from the class body from
# one explicitly assigned ``None``: ``None`` is a real default (#333).
_MISSING_CLASS_ATTR = object()

# Thread-local alias counter for deterministic auto-aliasing
_alias_state = threading.local()

# Relationships whose alias was generated automatically. Tracking them weakly keeps
# "was this alias explicit?" derivable without storing a per-instance flag.
_auto_aliased_relationships: weakref.WeakSet[Relationship] = weakref.WeakSet()

_BUILTIN_TYPES = {
    "str": str,
    "int": int,
    "float": float,
    "bool": bool,
    "list": list,
    "dict": dict,
    "Point": Point,
    "date": datetime.date,
    "time": datetime.time,
    "datetime": datetime.datetime,
    "timedelta": datetime.timedelta,
}

# Registry for automatic field hydration from raw database values (e.g. dicts, driver spatial objects, timestamps)
_HYDRATORS: dict[Any, Any] = {
    Point: Point.from_spatial,
    datetime.date: _hydrate_date,
    datetime.time: _hydrate_time,
    datetime.datetime: _hydrate_datetime,
    datetime.timedelta: _hydrate_timedelta,
}


def _field_attr_name(field_desc: Mapped[Any] | None, fallback: str) -> str:
    """Returns the Python attribute name used as the ``_values`` key for a field."""
    if field_desc is None:
        return fallback
    return field_desc.attr_name or fallback


def _db_property_name(field_desc: Mapped[Any] | None, fallback: str) -> str:
    """Returns the database property name a field is emitted as."""
    if field_desc is None:
        return fallback
    return field_desc.name or fallback


def _attr_name_for_property(model: type[Any], prop_name: str) -> str:
    """Maps a database property name back to its Python attribute name."""
    for attr, field_desc in getattr(model, "_schema_fields", {}).items():
        if _db_property_name(field_desc, attr) == prop_name:
            return attr
    return prop_name


def _normalise_entity_values(model: type[Any], values: dict[str, Any]) -> dict[str, Any]:
    """Maps database property names in constructor values to attribute names.

    Reading a stored node returns a mapping keyed by database property names, so
    ``Model(**row)`` must accept those names for fields declared with
    ``Field(name=...)`` and store them under the Python attribute name. Values
    may use either name, but not both for the same field.

    Args:
        model: Node or Relationship class being constructed.
        values: Keyword values supplied to the constructor.

    Returns:
        A new mapping keyed by attribute name for declared fields.

    Raises:
        VoyagerError: If one field is supplied by both its attribute and
            database property name.
    """
    schema = getattr(model, "_schema_fields", {})
    if not schema:
        return dict(values)
    normalised: dict[str, Any] = {}
    sources: dict[str, str] = {}
    for key, value in values.items():
        attr = key if key in schema else _attr_name_for_property(model, key)
        previous = sources.get(attr)
        if previous is not None and previous != key:
            db_name = _db_property_name(schema.get(attr), attr)
            raise VoyagerError(
                f"{model.__name__}() received both '{previous}' and '{key}' for field "
                f"'{attr}' (database name '{db_name}'). Use the attribute name or the "
                "database name, not both.",
                code="INVALID_INPUT",
            )
        sources[attr] = key
        normalised[attr] = value
    return normalised


def _validate_entity_required_fields(cls: type[Any], properties: Mapping[str, Any]) -> None:
    """Validates that every required model field is present and non-None in ``properties``."""
    schema = getattr(cls, "_schema_fields", {})
    for attr, field_desc in schema.items():
        db_name = _db_property_name(field_desc, attr)
        if attr in properties:
            val = properties[attr]
        elif db_name in properties:
            val = properties[db_name]
        else:
            if not field_desc.nullable and not field_desc.has_default:
                raise SchemaValidationError(
                    f"{cls.__name__} missing required field '{attr}' (property '{db_name}')",
                    code="SCHEMA_VALIDATION_ERROR",
                    context={"model": cls.__name__, "field": attr, "property": db_name},
                )
            continue
        if val is None and not field_desc.nullable:
            raise SchemaValidationError(
                f"{cls.__name__}.{attr} cannot be None: field is not nullable",
                code="SCHEMA_VALIDATION_ERROR",
                context={"model": cls.__name__, "field": attr, "property": db_name},
            )


def _hydrate_field_value(field_desc: Mapped[Any] | None, value: Any) -> Any:
    """Hydrates a raw property value (such as a dictionary or driver spatial object) into a rich type via the _HYDRATORS registry."""
    if field_desc is None or value is None:
        return value
    ann = getattr(field_desc, "type_annotation", None)
    if ann is None:
        return value
    if isinstance(ann, type) and isinstance(value, ann):
        # Special case: datetime is a subclass of date in Python stdlib.
        # If the annotation is specifically date, but value is datetime, convert via date hydrator.
        if ann is datetime.date and isinstance(value, datetime.datetime):
            return _hydrate_date(value)
        return value
    hydrator = _HYDRATORS.get(ann)
    if hydrator is not None:
        try:
            return hydrator(value)
        except Exception as exc:
            logger.debug(
                "Failed to hydrate field '%s' with value %r via %s: %s",
                getattr(field_desc, "name", "unknown"),
                value,
                hydrator,
                exc,
            )
            return value
    ann_name = getattr(ann, "__name__", "")
    for registered_type, h in _HYDRATORS.items():
        if getattr(registered_type, "__name__", "") == ann_name:
            try:
                return h(value)
            except Exception as exc:
                logger.debug(
                    "Failed to hydrate field '%s' with value %r via %s: %s",
                    getattr(field_desc, "name", "unknown"),
                    value,
                    h,
                    exc,
                )
                return value
    return value


def _get_next_alias(label: str) -> str:
    if not hasattr(_alias_state, "counters"):
        _alias_state.counters = defaultdict(int)
    key = label.lower()
    idx = _alias_state.counters[key]
    _alias_state.counters[key] += 1
    return f"_{key}_{idx}"


def reset_alias_counters() -> None:
    """Resets the thread-local auto-alias counters.

    Useful in unit tests and deterministic query generation scenarios to ensure
    starting aliases always begin from index 0.

    Example:
        >>> reset_alias_counters()
        >>> p = Person.alias()
        >>> p.alias
        '_person_0'
    """
    _alias_state.counters = defaultdict(int)


def _format_model_prop(model: Any, prop: str) -> str:
    name = getattr(model, "__name__", str(model)) if model is not None else ""
    return f"{name}.{prop}" if name else prop


def _extract_base_types(type_hint: Any) -> set[type]:
    """Extracts non-None concrete base types from a type hint."""
    if type_hint is None or type_hint is typing.Any:
        return set()

    if isinstance(type_hint, str):
        if type_hint in _BUILTIN_TYPES:
            return {_BUILTIN_TYPES[type_hint]}
        return set()

    origin = typing.get_origin(type_hint)
    if origin is not None:
        if origin is typing.Union or (hasattr(types, "UnionType") and origin is types.UnionType):
            args = typing.get_args(type_hint)
            res: set[type] = set()
            for arg in args:
                if arg is not type(None):
                    res.update(_extract_base_types(arg))
            return res
        if isinstance(origin, type):
            return {origin}

    if isinstance(type_hint, type):
        return {type_hint}

    return set()


def _unwrap_mapped_annotation(annotation: Any) -> Any:
    """Unwraps ``Mapped[T]`` annotations to ``T`` while leaving plain hints unchanged."""
    if annotation is Mapped:
        return Any
    if typing.get_origin(annotation) is Mapped:
        args = typing.get_args(annotation)
        return args[0] if args else Any
    return annotation


def _validate_field_declaration(cls: type, attr_name: str, field: Mapped[Any]) -> None:
    """Validates Field constraint declarations against the class annotation at definition time."""
    field._owner = cls
    if field.name is None:
        field.name = attr_name

    # Check for empty ranges, negative lengths, invalid pattern if not already caught
    if field.min_length is not None and field.min_length < 0:
        raise FieldConstraintError(
            cls,
            attr_name,
            "min_length",
            field.min_length,
            f"{cls.__name__}.{attr_name}: min_length cannot be negative ({field.min_length})",
        )
    if field.max_length is not None and field.max_length < 0:
        raise FieldConstraintError(
            cls,
            attr_name,
            "max_length",
            field.max_length,
            f"{cls.__name__}.{attr_name}: max_length cannot be negative ({field.max_length})",
        )
    if (
        field.min_length is not None
        and field.max_length is not None
        and field.min_length > field.max_length
    ):
        raise FieldConstraintError(
            cls,
            attr_name,
            "min_length",
            field.min_length,
            f"{cls.__name__}.{attr_name}: min_length ({field.min_length}) cannot be greater than max_length ({field.max_length})",
        )
    if field.choices is not None and len(field.choices) == 0:
        raise FieldConstraintError(
            cls,
            attr_name,
            "choices",
            field.choices,
            f"{cls.__name__}.{attr_name}: choices cannot be empty",
        )
    if field.ge is not None and field.le is not None and field.ge > field.le:
        raise FieldConstraintError(
            cls,
            attr_name,
            "ge",
            field.ge,
            f"{cls.__name__}.{attr_name}: ge ({field.ge}) cannot be greater than le ({field.le})",
        )
    if field.ge is not None and field.lt is not None and field.ge >= field.lt:
        raise FieldConstraintError(
            cls,
            attr_name,
            "ge",
            field.ge,
            f"{cls.__name__}.{attr_name}: ge ({field.ge}) cannot be greater than or equal to lt ({field.lt})",
        )
    if field.gt is not None and field.le is not None and field.gt >= field.le:
        raise FieldConstraintError(
            cls,
            attr_name,
            "gt",
            field.gt,
            f"{cls.__name__}.{attr_name}: gt ({field.gt}) cannot be greater than or equal to le ({field.le})",
        )
    if field.gt is not None and field.lt is not None and field.gt >= field.lt:
        raise FieldConstraintError(
            cls,
            attr_name,
            "gt",
            field.gt,
            f"{cls.__name__}.{attr_name}: gt ({field.gt}) cannot be greater than or equal to lt ({field.lt})",
        )

    # Check constraint compatibility with annotated type
    type_hint = field.type_annotation
    base_types = _extract_base_types(type_hint)
    if not base_types:
        return

    type_name = getattr(type_hint, "__name__", str(type_hint))

    # pattern: only str
    if field.pattern is not None:
        if not any(issubclass(t, str) for t in base_types if isinstance(t, type)):
            raise FieldConstraintError(
                cls,
                attr_name,
                "pattern",
                field.pattern,
                f"{cls.__name__}.{attr_name}: constraint 'pattern' is not supported for type '{type_name}'",
            )

    # ge, gt, le, lt: numeric (int, float), NOT bool
    has_numeric = (
        field.ge is not None or field.gt is not None or field.le is not None or field.lt is not None
    )
    if has_numeric:
        c_name = (
            "ge"
            if field.ge is not None
            else ("gt" if field.gt is not None else ("le" if field.le is not None else "lt"))
        )
        val = getattr(field, c_name)
        if any(issubclass(t, bool) for t in base_types if isinstance(t, type)):
            raise FieldConstraintError(
                cls,
                attr_name,
                c_name,
                val,
                f"{cls.__name__}.{attr_name}: bool fields do not support numeric bounds",
            )
        if not any(issubclass(t, (int, float)) for t in base_types if isinstance(t, type)):
            raise FieldConstraintError(
                cls,
                attr_name,
                c_name,
                val,
                f"{cls.__name__}.{attr_name}: constraint '{c_name}' is not supported for type '{type_name}'",
            )

    # min_length, max_length: str and list
    if field.min_length is not None or field.max_length is not None:
        c_name = "min_length" if field.min_length is not None else "max_length"
        val = getattr(field, c_name)
        if not any(issubclass(t, (str, list)) for t in base_types if isinstance(t, type)):
            raise FieldConstraintError(
                cls,
                attr_name,
                c_name,
                val,
                f"{cls.__name__}.{attr_name}: constraint '{c_name}' is not supported for type '{type_name}'",
            )


class Mapped(Generic[_T]):
    r"""Typed property descriptor supporting entity reads/writes and query expressions.

    Class-level access (``Person.age``) yields a typed ``BoundField[T]`` for query
    filtering and projections; instance-level access (``person.age``) reads and writes
    the stored property value typed as ``T``.

    Attributes:
        default: Default value if not assigned during model instantiation.
        name: Property key name in the underlying graph database.
        unique: Flag indicating a UNIQUE property database constraint.
        index: Flag indicating a database index should be created on this property.
        primary_key: Convenience flag setting both unique=True and index=True (and nullable=False).
        nullable: Whether the field can store null values. ``None`` (the default) infers it
            from the type annotation when the model class is built; an explicit
            ``True``/``False`` wins over the annotation. Primary keys are always non-nullable.
        nullable_explicit: The explicit ``nullable`` value passed by the caller, or ``None``
            when nullability was inferred from the annotation.
        type_annotation: The resolved Python type class (e.g. `str`, `int`).
        pattern: Regex pattern string or compiled Pattern for string validation.
            Maps to JSON Schema keyword `pattern`.
        ge: Numeric lower bound (greater than or equal).
            Maps to JSON Schema keyword `minimum`.
        gt: Numeric exclusive lower bound (strictly greater than).
            Maps to JSON Schema keyword `exclusiveMinimum`.
        le: Numeric upper bound (less than or equal).
            Maps to JSON Schema keyword `maximum`.
        lt: Numeric exclusive upper bound (strictly less than).
            Maps to JSON Schema keyword `exclusiveMaximum`.
        min_length: Minimum length for strings and lists.
            Maps to JSON Schema keyword `minLength`.
        max_length: Maximum length for strings and lists.
            Maps to JSON Schema keyword `maxLength`.
        choices: Allowed enumeration values compared by equality.
            Maps to JSON Schema keyword `enum`.

    Example:
        >>> class Person(Node):
        ...     name: Mapped[str] = Field(min_length=1, max_length=200)
        ...     email: Mapped[str] = Field(unique=True, pattern=r"^[^@\s]+@[^@\s]+\.[^@\s]+$")
        ...     age: Mapped[int] = Field(ge=0, le=150)
        ...     status: Mapped[str] = Field(choices=["active", "inactive"])
        >>> Person(name="Ada", email="ada@example.com", age=36, status="active").email
        'ada@example.com'
    """

    def __init__(
        self,
        default: Any = ...,
        *,
        default_factory: Any = None,
        name: str | None = None,
        unique: bool = False,
        index: bool = False,
        primary_key: bool = False,
        nullable: bool | None = None,
        type_annotation: Any = None,
        index_type: str | None = None,
        description: str | None = None,
        pattern: str | re.Pattern[str] | None = None,
        ge: int | float | None = None,
        gt: int | float | None = None,
        le: int | float | None = None,
        lt: int | float | None = None,
        min_length: int | None = None,
        max_length: int | None = None,
        choices: Sequence[Any] | None = None,
    ) -> None:
        """Initializes a graph property Field descriptor.

        Args:
            default: Default fallback value for this property.
            default_factory: Zero-argument callable producing a default value.
            name: Custom database property name (defaults to attribute name).
            unique: Whether to enforce a unique constraint.
            index: Whether to create a search index on this property.
            primary_key: Convenience flag setting both unique=True and index=True.
            nullable: Whether the field can store null values. ``None`` infers it from the
                annotation at class build; an explicit value wins. Primary keys are always
                non-nullable.
            type_annotation: Python type annotation class.
            index_type: Optional index type string ('BTREE', 'TEXT', 'POINT', 'VECTOR').
            description: Optional human-readable description of this property.
            pattern: Regular expression pattern string or compiled Pattern (JSON Schema: pattern).
            ge: Lower bound: greater than or equal (JSON Schema: minimum).
            gt: Exclusive lower bound: strictly greater than (JSON Schema: exclusiveMinimum).
            le: Upper bound: less than or equal (JSON Schema: maximum).
            lt: Exclusive upper bound: strictly less than (JSON Schema: exclusiveMaximum).
            min_length: Minimum length for string or list (JSON Schema: minLength).
            max_length: Maximum length for string or list (JSON Schema: maxLength).
            choices: Allowed values sequence compared by equality (JSON Schema: enum).
        """
        if default is not ... and default_factory is not None:
            raise TypeError("Field cannot specify both 'default' and 'default_factory'.")
        self.default = default
        self.default_factory = default_factory
        self.name = name
        self.attr_name: str | None = None
        self.primary_key = primary_key
        self.unique = unique or primary_key
        self.index = index or primary_key
        self.nullable_explicit = nullable
        self.nullable = False if primary_key else (True if nullable is None else nullable)
        self.index_type = index_type or ("BTREE" if self.index else None)
        self.description = description
        type_annotation = _unwrap_mapped_annotation(type_annotation)
        if isinstance(type_annotation, str) and type_annotation in _BUILTIN_TYPES:
            self.type_annotation = _BUILTIN_TYPES[type_annotation]
        else:
            self.type_annotation = type_annotation
        self._owner: type | None = None

        # Value constraints (#282)
        # 1. pattern check
        self.pattern = pattern
        self._compiled_pattern: re.Pattern[str] | None = None
        if pattern is not None:
            if isinstance(pattern, re.Pattern):
                self._compiled_pattern = pattern
            elif isinstance(pattern, str):
                try:
                    self._compiled_pattern = re.compile(pattern)
                except re.error as exc:
                    raise FieldConstraintError(
                        None,
                        name or "",
                        "pattern",
                        pattern,
                        f"Invalid regex pattern {pattern!r}: {exc}",
                    ) from exc
            else:
                raise FieldConstraintError(
                    None,
                    name or "",
                    "pattern",
                    pattern,
                    f"pattern must be a str or compiled re.Pattern, got {type(pattern).__name__}",
                )

        # 2. bool is not allowed for numeric bounds (Requirement 2 & 4)
        for bound_name, bound_val in (("ge", ge), ("gt", gt), ("le", le), ("lt", lt)):
            if bound_val is not None:
                if isinstance(bound_val, bool) or not isinstance(bound_val, (int, float)):
                    raise FieldConstraintError(
                        None,
                        name or "",
                        bound_name,
                        bound_val,
                        f"bool is not allowed for numeric {bound_name} constraint",
                    )

        # Range checks: ge/gt greater than le/lt (or empty range)
        if ge is not None and le is not None and ge > le:
            raise FieldConstraintError(
                None,
                name or "",
                "ge",
                ge,
                f"ge ({ge}) cannot be greater than le ({le})",
            )
        if ge is not None and lt is not None and ge >= lt:
            raise FieldConstraintError(
                None,
                name or "",
                "ge",
                ge,
                f"ge ({ge}) cannot be greater than or equal to lt ({lt})",
            )
        if gt is not None and le is not None and gt >= le:
            raise FieldConstraintError(
                None,
                name or "",
                "gt",
                gt,
                f"gt ({gt}) cannot be greater than or equal to le ({le})",
            )
        if gt is not None and lt is not None and gt >= lt:
            raise FieldConstraintError(
                None,
                name or "",
                "gt",
                gt,
                f"gt ({gt}) cannot be greater than or equal to lt ({lt})",
            )

        self.ge = ge
        self.gt = gt
        self.le = le
        self.lt = lt

        # 3. min_length / max_length
        if min_length is not None and min_length < 0:
            raise FieldConstraintError(
                None,
                name or "",
                "min_length",
                min_length,
                f"min_length cannot be negative ({min_length})",
            )
        if max_length is not None and max_length < 0:
            raise FieldConstraintError(
                None,
                name or "",
                "max_length",
                max_length,
                f"max_length cannot be negative ({max_length})",
            )
        if min_length is not None and max_length is not None and min_length > max_length:
            raise FieldConstraintError(
                None,
                name or "",
                "min_length",
                min_length,
                f"min_length ({min_length}) cannot be greater than max_length ({max_length})",
            )

        self.min_length = min_length
        self.max_length = max_length

        # 4. choices
        if choices is not None:
            if len(choices) == 0:
                raise FieldConstraintError(
                    None,
                    name or "",
                    "choices",
                    choices,
                    "choices cannot be empty",
                )
            self.choices: Sequence[Any] | None = list(choices)
        else:
            self.choices = None

    def to_json_schema_constraints(self) -> dict[str, Any]:
        """Returns declared value constraints mapped to JSON Schema keywords (#125).

        Keyword mapping:
            - pattern -> pattern
            - ge -> minimum
            - gt -> exclusiveMinimum
            - le -> maximum
            - lt -> exclusiveMaximum
            - min_length -> minLength (minItems for a list annotation)
            - max_length -> maxLength (maxItems for a list annotation)
            - choices -> enum

        ``validate_value`` matches ``pattern`` against the whole string, while
        JSON Schema ``pattern`` is unanchored, so a pattern that is not already
        wrapped in ``^...$`` is emitted as ``^(?:pattern)$``. When the annotation
        allows both ``str`` and ``list``, both length keywords are emitted (each
        applies only to its own JSON type).

        Returns:
            Dictionary of JSON Schema keyword constraints.
        """
        mapping: dict[str, Any] = {}
        if self.pattern is not None:
            pat = self.pattern if isinstance(self.pattern, str) else self.pattern.pattern
            anchored = pat.startswith("^") and pat.endswith("$") and not pat.endswith("\\$")
            mapping["pattern"] = pat if anchored else f"^(?:{pat})$"
        if self.ge is not None:
            mapping["minimum"] = self.ge
        if self.gt is not None:
            mapping["exclusiveMinimum"] = self.gt
        if self.le is not None:
            mapping["maximum"] = self.le
        if self.lt is not None:
            mapping["exclusiveMaximum"] = self.lt
        base_types = _extract_base_types(self.type_annotation)
        length_keys: list[tuple[str, str]] = []
        if list in base_types:
            length_keys.append(("minItems", "maxItems"))
        if str in base_types or not length_keys:
            length_keys.append(("minLength", "maxLength"))
        for min_key, max_key in length_keys:
            if self.min_length is not None:
                mapping[min_key] = self.min_length
            if self.max_length is not None:
                mapping[max_key] = self.max_length
        if self.choices is not None:
            mapping["enum"] = list(self.choices)
        return mapping

    def validate_value(self, value: Any, model: type | str | None = None) -> None:
        """Validates a property value against this field's declared value constraints.

        Args:
            value: Property value to validate.
            model: Optional owning model class or model name for error reporting.

        Raises:
            FieldConstraintError: If the value violates any declared constraint.
        """
        owner = model if model is not None else self._owner
        prop_name = self.name or ""

        # None handling: None skips all value constraint checks, regardless of nullable.
        if value is None:
            return

        # pattern
        if self._compiled_pattern is not None:
            if not isinstance(value, str):
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "pattern",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: pattern constraint requires str, got {type(value).__name__}",
                )
            if not self._compiled_pattern.fullmatch(value):
                pat_str = (
                    self.pattern.pattern
                    if isinstance(self.pattern, re.Pattern)
                    else str(self.pattern)
                )
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "pattern",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} does not match pattern {pat_str!r}",
                )

        # ge, gt, le, lt (bool must NOT pass as int)
        has_numeric = (
            self.ge is not None or self.gt is not None or self.le is not None or self.lt is not None
        )
        if has_numeric:
            if isinstance(value, bool):
                c_name = (
                    "ge"
                    if self.ge is not None
                    else ("gt" if self.gt is not None else ("le" if self.le is not None else "lt"))
                )
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    c_name,
                    value,
                    f"{_format_model_prop(owner, prop_name)}: bool value {value!r} is not allowed for numeric {c_name} constraint",
                )
            if not isinstance(value, (int, float)):
                c_name = (
                    "ge"
                    if self.ge is not None
                    else ("gt" if self.gt is not None else ("le" if self.le is not None else "lt"))
                )
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    c_name,
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} is not numeric",
                )
            if isinstance(value, float) and math.isnan(value):
                c_name = (
                    "ge"
                    if self.ge is not None
                    else ("gt" if self.gt is not None else ("le" if self.le is not None else "lt"))
                )
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    c_name,
                    value,
                    f"{_format_model_prop(owner, prop_name)}: NaN value {value!r} is not allowed for numeric {c_name} constraint",
                )
            if self.ge is not None and value < self.ge:
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "ge",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} violates ge >= {self.ge}",
                )
            if self.gt is not None and value <= self.gt:
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "gt",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} violates gt > {self.gt}",
                )
            if self.le is not None and value > self.le:
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "le",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} violates le <= {self.le}",
                )
            if self.lt is not None and value >= self.lt:
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "lt",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} violates lt < {self.lt}",
                )

        # min_length, max_length
        if self.min_length is not None or self.max_length is not None:
            if not isinstance(value, (str, list)):
                c_name = "min_length" if self.min_length is not None else "max_length"
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    c_name,
                    value,
                    f"{_format_model_prop(owner, prop_name)}: length constraints apply to str and list, got {type(value).__name__}",
                )
            length = len(value)
            if self.min_length is not None and length < self.min_length:
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "min_length",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: length {length} is less than min_length {self.min_length}",
                )
            if self.max_length is not None and length > self.max_length:
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "max_length",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: length {length} is greater than max_length {self.max_length}",
                )

        # choices (compares by equality)
        if self.choices is not None:
            if not any(value == choice for choice in self.choices):
                raise FieldConstraintError(
                    owner,
                    prop_name,
                    "choices",
                    value,
                    f"{_format_model_prop(owner, prop_name)}: value {value!r} is not in choices {list(self.choices)!r}",
                )

        # bool is a subclass of int in Python; reject it for int/float fields.
        if isinstance(value, bool):
            base_types = _extract_base_types(self.type_annotation)
            if (
                base_types
                and not any(issubclass(t, bool) for t in base_types if isinstance(t, type))
                and any(issubclass(t, (int, float)) for t in base_types if isinstance(t, type))
            ):
                expected = ", ".join(sorted(t.__name__ for t in base_types if isinstance(t, type)))
                raise SchemaValidationError(
                    f"{_format_model_prop(owner, prop_name)}: bool value {value!r} is not valid for field type {expected}",
                    code="SCHEMA_VALIDATION_ERROR",
                    context={
                        "model": getattr(owner, "__name__", str(owner)),
                        "field": prop_name,
                        "expected_type": expected,
                        "actual_type": "bool",
                    },
                )

    @property
    def has_default(self) -> bool:
        """Returns whether this field declares a default value or factory."""
        return self.default is not ... or self.default_factory is not None

    def resolve_default(self) -> Any:
        """Returns a fresh default value for a new instance.

        Plain ``list``, ``dict`` and ``set`` defaults are deep-copied for every
        invocation so mutable values are never shared between instances (nested
        containers included). A default factory is called for each invocation.
        """
        if self.default_factory is not None:
            return self.default_factory()
        if isinstance(self.default, (list, dict, set)):
            return copy.deepcopy(self.default)
        return self.default

    def __set_name__(self, owner: type, name: str) -> None:
        """Captures the assigned class attribute name and any custom property name.

        Args:
            owner: The owning class object.
            name: The attribute name string.
        """
        self.attr_name = name
        if self.name is None:
            self.name = name
        self._owner = owner

    @overload
    def __get__(self, instance: None, owner: type[Any] | None = None) -> BoundField[_T]: ...

    @overload
    def __get__(self, instance: object, owner: type[Any] | None = None) -> _T: ...

    def __get__(self, instance: Any, owner: type[Any] | None = None) -> Any:
        """Returns a ``BoundField[T]`` on class access or stored value ``T`` on instance access."""
        owner_cls = owner if owner is not None else self._owner
        if instance is None:
            return BoundField("", self.name or "", model_class=owner_cls)
        if getattr(instance, "_is_query_alias", False):
            assert self.name is not None
            alias_str = getattr(instance, "_alias", "")
            bound_fields = getattr(instance, "_bound_fields", None)
            if isinstance(bound_fields, dict):
                bound = bound_fields.get(self.name)
                if bound is None:
                    bound = BoundField(alias_str, self.name, model_class=owner_cls)
                    bound_fields[self.name] = bound
                return bound
            return BoundField(alias_str, self.name, model_class=owner_cls)
        assert self.name is not None
        key = self.attr_name or self.name
        values = getattr(instance, "_values", None)
        if isinstance(values, dict) and key in values:
            return values[key]
        if self.default_factory is not None:
            val = self.default_factory()
            if isinstance(values, dict):
                values[key] = val
            return val
        if self.default is not ...:
            return self.default
        if _annotation_is_nullable(self.type_annotation):
            return None
        raise AttributeError(
            f"'{type(instance).__name__}' object has no attribute '{key}': "
            f"the field was never set and has no default."
        )

    def __set__(self, instance: Any, value: _T) -> None:
        """Sets a property value on an entity instance."""
        assert self.name is not None
        if not hasattr(instance, "_values"):
            object.__setattr__(instance, "_values", {})
        if not hasattr(instance, "_dirty_fields"):
            object.__setattr__(instance, "_dirty_fields", {})
        if not hasattr(instance, "_defaulted_fields"):
            object.__setattr__(instance, "_defaulted_fields", set())
        key = self.attr_name or self.name
        hydrated = _hydrate_field_value(self, value)
        self.validate_value(hydrated, type(instance))
        instance._values[key] = hydrated
        instance._dirty_fields[key] = hydrated
        instance._defaulted_fields.discard(key)

    def bind(self, alias: str) -> BoundField[_T]:
        """Explicitly binds this property field to a target variable alias.

        Args:
            alias: Target query variable alias string (e.g. 'p', 'actor').

        Returns:
            A BoundField instance referencing the variable and property.
        """
        assert self.name is not None
        return BoundField(alias, self.name, model_class=self._owner)

    def __repr__(self) -> str:
        owner_name = self._owner.__name__ if self._owner else ""
        if owner_name:
            return f"{owner_name}.{self.name}"
        return f"Mapped({self.name})"

    def __hash__(self) -> int:
        # Defining __eq__ would otherwise make Mapped unhashable; keep identity hashing.
        return id(self)

    def __eq__(self, other: Any) -> Any:  # type: ignore[override]  # Field descriptors support identity equality and PredicateExpr generation
        if isinstance(other, Mapped) and self is other:
            return True
        return PredicateExpr("", self.name or "", "eq", other, model_class=self._owner)

    def __ne__(self, other: Any) -> Any:  # type: ignore[override]  # Field descriptors support identity inequality and PredicateExpr generation
        if isinstance(other, Mapped) and self is other:
            return False
        return PredicateExpr("", self.name or "", "neq", other, model_class=self._owner)

    def __gt__(self, other: Any) -> PredicateExpr:
        return PredicateExpr("", self.name or "", "gt", other, model_class=self._owner)

    def __ge__(self, other: Any) -> PredicateExpr:
        return PredicateExpr("", self.name or "", "gte", other, model_class=self._owner)

    def __lt__(self, other: Any) -> PredicateExpr:
        return PredicateExpr("", self.name or "", "lt", other, model_class=self._owner)

    def __le__(self, other: Any) -> PredicateExpr:
        return PredicateExpr("", self.name or "", "lte", other, model_class=self._owner)

    def contains(self, substring: Any) -> PredicateExpr:
        """Creates a string substring predicate `self CONTAINS substring`."""
        return PredicateExpr("", self.name or "", "contains", substring, model_class=self._owner)

    def in_(self, other: Any) -> PredicateExpr:
        """Creates an IN list membership predicate `self IN values`."""
        val_list = list(other) if isinstance(other, (list, tuple, set)) else other
        return PredicateExpr("", self.name or "", "in", val_list, model_class=self._owner)

    def not_in(self, other: Any) -> PredicateExpr:
        """Creates a NOT IN list membership predicate `self NOT IN values`."""
        val_list = list(other) if isinstance(other, (list, tuple, set)) else other
        return PredicateExpr("", self.name or "", "not_in", val_list, model_class=self._owner)

    def startswith(self, prefix: Any) -> PredicateExpr:
        """Creates a prefix predicate `self STARTS WITH prefix`."""
        return PredicateExpr("", self.name or "", "starts_with", prefix, model_class=self._owner)

    def endswith(self, suffix: Any) -> PredicateExpr:
        """Creates a suffix predicate `self ENDS WITH suffix`."""
        return PredicateExpr("", self.name or "", "ends_with", suffix, model_class=self._owner)

    def __add__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            PropExpr("", self.name or "", model_class=self._owner), "+", to_expression(other)
        )

    def __radd__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            to_expression(other), "+", PropExpr("", self.name or "", model_class=self._owner)
        )

    def __sub__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            PropExpr("", self.name or "", model_class=self._owner), "-", to_expression(other)
        )

    def __rsub__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            to_expression(other), "-", PropExpr("", self.name or "", model_class=self._owner)
        )

    def __mul__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            PropExpr("", self.name or "", model_class=self._owner), "*", to_expression(other)
        )

    def __rmul__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            to_expression(other), "*", PropExpr("", self.name or "", model_class=self._owner)
        )

    def __truediv__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            PropExpr("", self.name or "", model_class=self._owner), "/", to_expression(other)
        )

    def __rtruediv__(self, other: Any) -> BinaryExpr:
        from voyager_ogm.expressions import BinaryExpr, PropExpr, to_expression

        return BinaryExpr(
            to_expression(other), "/", PropExpr("", self.name or "", model_class=self._owner)
        )

    def count(self) -> AggregationExpr:
        """Returns a `COUNT(self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "count", model_class=self._owner)

    def avg(self) -> AggregationExpr:
        """Returns an `AVG(self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "avg", model_class=self._owner)

    def sum(self) -> AggregationExpr:
        """Returns a `SUM(self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "sum", model_class=self._owner)

    def min(self) -> AggregationExpr:
        """Returns a `MIN(self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "min", model_class=self._owner)

    def max(self) -> AggregationExpr:
        """Returns a `MAX(self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "max", model_class=self._owner)

    def collect(self) -> AggregationExpr:
        """Returns a `COLLECT(self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "collect", model_class=self._owner)

    def count_distinct(self) -> AggregationExpr:
        """Returns a `COUNT(DISTINCT self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "count_distinct", model_class=self._owner)

    def collect_distinct(self) -> AggregationExpr:
        """Returns a `COLLECT(DISTINCT self)` column aggregation expression."""
        return AggregationExpr("", self.name or "", "collect_distinct", model_class=self._owner)

    def distance_to(self, other: Any) -> FunctionExpr:
        """Computes spatial distance expression `point.distance(field, other)`.

        Args:
            other: A Point, BoundField, or Expression.

        Returns:
            FunctionExpr representing the spatial distance expression.
        """
        name = self.name or ""
        bf: BoundField[Any] = BoundField("", name, model_class=self._owner)
        return bf.distance_to(other)


class _VectorPropertyDescriptor(Mapped[_T]):
    """Internal descriptor backing :func:`VectorProperty` declarations."""

    def __init__(
        self,
        dimensions: int,
        similarity: str = "cosine",
        *,
        index_name: str | None = None,
        default: Any = ...,
        default_factory: Any = None,
        name: str | None = None,
        nullable: bool = True,
        type_annotation: Any = None,
    ) -> None:
        if not isinstance(dimensions, int) or dimensions <= 0:
            raise ValueError(f"Vector dimensions must be a positive integer, got {dimensions!r}")
        sim_norm = similarity.strip().lower()
        if sim_norm not in ("cosine", "euclidean", "l2", "dot", "inner_product", "ip"):
            raise ValueError(
                f"Unsupported vector similarity metric '{similarity}'. "
                "Expected 'cosine', 'euclidean' (or 'l2'), or 'dot' (or 'inner_product')."
            )
        canonical_sim = (
            "euclidean"
            if sim_norm == "l2"
            else ("dot" if sim_norm in ("inner_product", "ip") else sim_norm)
        )
        self.dimensions = dimensions
        self.similarity = canonical_sim
        self.index_name = index_name
        super().__init__(
            default=default,
            default_factory=default_factory,
            name=name,
            unique=False,
            index=True,
            primary_key=False,
            nullable=nullable,
            type_annotation=type_annotation or list[float],
            index_type="VECTOR",
        )


@overload
def Field(
    default: _T,
    *,
    name: str | None = None,
    unique: bool = False,
    index: bool = False,
    primary_key: bool = False,
    nullable: bool | None = None,
    type_annotation: Any = None,
    index_type: str | None = None,
    description: str | None = None,
    pattern: str | re.Pattern[str] | None = None,
    ge: int | float | None = None,
    gt: int | float | None = None,
    le: int | float | None = None,
    lt: int | float | None = None,
    min_length: int | None = None,
    max_length: int | None = None,
    choices: Sequence[Any] | None = None,
) -> Mapped[_T]: ...


@overload
def Field(
    *,
    default_factory: Callable[[], _T],
    name: str | None = None,
    unique: bool = False,
    index: bool = False,
    primary_key: bool = False,
    nullable: bool | None = None,
    type_annotation: Any = None,
    index_type: str | None = None,
    description: str | None = None,
    pattern: str | re.Pattern[str] | None = None,
    ge: int | float | None = None,
    gt: int | float | None = None,
    le: int | float | None = None,
    lt: int | float | None = None,
    min_length: int | None = None,
    max_length: int | None = None,
    choices: Sequence[Any] | None = None,
) -> Mapped[_T]: ...


@overload
def Field(
    *,
    name: str | None = None,
    unique: bool = False,
    index: bool = False,
    primary_key: bool = False,
    nullable: bool | None = None,
    type_annotation: Any = None,
    index_type: str | None = None,
    description: str | None = None,
    pattern: str | re.Pattern[str] | None = None,
    ge: int | float | None = None,
    gt: int | float | None = None,
    le: int | float | None = None,
    lt: int | float | None = None,
    min_length: int | None = None,
    max_length: int | None = None,
    choices: Sequence[Any] | None = None,
) -> Mapped[_T]: ...  # type: ignore[type-var]  # PEP 681 required field overload infers _T from target annotation


def Field(
    default: Any = ...,
    *,
    default_factory: Any = None,
    name: str | None = None,
    unique: bool = False,
    index: bool = False,
    primary_key: bool = False,
    nullable: bool | None = None,
    type_annotation: Any = None,
    index_type: str | None = None,
    description: str | None = None,
    pattern: str | re.Pattern[str] | None = None,
    ge: int | float | None = None,
    gt: int | float | None = None,
    le: int | float | None = None,
    lt: int | float | None = None,
    min_length: int | None = None,
    max_length: int | None = None,
    choices: Sequence[Any] | None = None,
) -> Mapped[Any]:
    """Declares a typed graph property descriptor with constraints and schema metadata."""
    return Mapped(
        default=default,
        default_factory=default_factory,
        name=name,
        unique=unique,
        index=index,
        primary_key=primary_key,
        nullable=nullable,
        type_annotation=type_annotation,
        index_type=index_type,
        description=description,
        pattern=pattern,
        ge=ge,
        gt=gt,
        le=le,
        lt=lt,
        min_length=min_length,
        max_length=max_length,
        choices=choices,
    )


@overload
def VectorProperty(
    dimensions: int,
    similarity: str = "cosine",
    *,
    index_name: str | None = None,
    default: _T,
    name: str | None = None,
    nullable: bool = True,
    type_annotation: Any = None,
) -> Mapped[_T]: ...


@overload
def VectorProperty(
    dimensions: int,
    similarity: str = "cosine",
    *,
    index_name: str | None = None,
    default_factory: Callable[[], _T],
    name: str | None = None,
    nullable: bool = True,
    type_annotation: Any = None,
) -> Mapped[_T]: ...


@overload
def VectorProperty(
    dimensions: int,
    similarity: str = "cosine",
    *,
    index_name: str | None = None,
    name: str | None = None,
    nullable: bool = True,
    type_annotation: Any = None,
) -> Mapped[list[float]]: ...


def VectorProperty(
    dimensions: int,
    similarity: str = "cosine",
    *,
    index_name: str | None = None,
    default: Any = ...,
    default_factory: Any = None,
    name: str | None = None,
    nullable: bool = True,
    type_annotation: Any = None,
) -> Mapped[Any]:
    """Declarative vector embedding property descriptor for Vector Search and GraphRAG."""
    return _VectorPropertyDescriptor(
        dimensions=dimensions,
        similarity=similarity,
        index_name=index_name,
        default=default,
        default_factory=default_factory,
        name=name,
        nullable=nullable,
        type_annotation=type_annotation,
    )


_BoundFieldBase = Expression


class BoundField(_BoundFieldBase, Generic[_T]):
    """A field bound to a specific node or relationship alias instance or class.

    Overloads comparison, arithmetic, and boolean operators to produce AST `Expression`
    and `PredicateExpr` objects for query building.

    Attributes:
        target_alias: Variable alias of the node or edge (e.g. 'p', 'm').
        field_name: Property name on the entity.
    """

    def __init__(
        self,
        target_alias: str,
        field_name: str,
        model_class: type | None = None,
    ) -> None:
        """Initializes a BoundField.

        Args:
            target_alias: Entity variable alias in the query.
            field_name: Property name on the entity.
            model_class: Optional owning model class for class-level resolution.
        """
        self.target_alias = target_alias
        self.field_name = field_name
        self.target = target_alias
        self.field = field_name
        self.model_class = model_class

    def to_spec(self) -> tuple[str, str, str]:
        """Returns the AST property specification tuple `('prop', var, prop)`."""
        _validate_utf8_string(self.target_alias, "Bound field target")
        _validate_utf8_string(self.field_name, "Bound field property")
        return ("prop", self.target_alias, self.field_name)

    def __hash__(self) -> int:
        """Returns the hash of this bound field based on its target alias, property name, and model class."""
        return hash((self.target_alias, self.field_name, self.model_class))

    def __bool__(self) -> bool:
        """Explicitly disallows evaluating a BoundField in a boolean context."""
        raise TypeError(
            f"Evaluating a BoundField ('{self.target_alias}.{self.field_name}') in a boolean context "
            "(e.g. 'if node.prop:') is not supported. "
            f"To inspect in-memory property values, read the entity attribute directly instead."
        )

    def __repr__(self) -> str:
        return f"{self.target_alias}.{self.field_name}"

    def __eq__(self, other: object) -> bool | PredicateExpr:  # type: ignore[override]  # ty: ignore[incompatible-method-override]  # BoundField equality builds PredicateExpr
        """Creates an equality predicate ``alias.prop = value``.

        Two BoundField objects with the same alias/field/model compare equal as
        Python objects. Returning ``True`` for that case (rather than a
        predicate) keeps hash-based set membership and dict-key lookup working;
        a predicate would raise in a boolean context and break those protocols.
        """
        if isinstance(other, BoundField) and (
            self.target_alias,
            self.field_name,
            self.model_class,
        ) == (
            other.target_alias,
            other.field_name,
            other.model_class,
        ):
            return True
        return PredicateExpr(
            self.target_alias, self.field_name, "eq", other, model_class=self.model_class
        )

    def __gt__(self, other: _T | _ExpressionBase) -> PredicateExpr:
        """Creates a greater-than predicate `alias.prop > value`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "gt", other, model_class=self.model_class
        )

    def __ge__(self, other: _T | _ExpressionBase) -> PredicateExpr:
        """Creates a greater-than-or-equal predicate `alias.prop >= value`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "gte", other, model_class=self.model_class
        )

    def __lt__(self, other: _T | _ExpressionBase) -> PredicateExpr:
        """Creates a less-than predicate `alias.prop < value`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "lt", other, model_class=self.model_class
        )

    def __le__(self, other: _T | _ExpressionBase) -> PredicateExpr:
        """Creates a less-than-or-equal predicate `alias.prop <= value`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "lte", other, model_class=self.model_class
        )

    def __ne__(self, other: object) -> PredicateExpr:  # type: ignore[override]  # BoundField inequality builds PredicateExpr
        """Creates a not-equal predicate `alias.prop != value`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "ne", other, model_class=self.model_class
        )

    def in_(self, other: Sequence[_T] | AbstractSet[_T] | _ExpressionBase) -> PredicateExpr:
        """Creates an IN list membership predicate `alias.prop IN values`."""
        val_list = list(other) if isinstance(other, (list, tuple, set)) else other
        return PredicateExpr(
            self.target_alias, self.field_name, "in", val_list, model_class=self.model_class
        )

    def not_in(self, other: Sequence[_T] | AbstractSet[_T] | _ExpressionBase) -> PredicateExpr:
        """Creates a NOT IN list membership predicate `alias.prop NOT IN values`."""
        val_list = list(other) if isinstance(other, (list, tuple, set)) else other
        return PredicateExpr(
            self.target_alias, self.field_name, "not_in", val_list, model_class=self.model_class
        )

    def startswith(  # ty: ignore[incompatible-method-override]
        self: BoundField[str] | BoundField[str | None],
        prefix: str | _ExpressionBase,
    ) -> PredicateExpr:
        """Creates a prefix predicate `alias.prop STARTS WITH prefix`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "starts_with", prefix, model_class=self.model_class
        )

    def endswith(  # ty: ignore[incompatible-method-override]
        self: BoundField[str] | BoundField[str | None],
        suffix: str | _ExpressionBase,
    ) -> PredicateExpr:
        """Creates a suffix predicate `alias.prop ENDS WITH suffix`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "ends_with", suffix, model_class=self.model_class
        )

    def contains(  # ty: ignore[incompatible-method-override]
        self: BoundField[str] | BoundField[str | None],
        substring: str | _ExpressionBase,
    ) -> PredicateExpr:
        """Creates a string substring predicate `alias.prop CONTAINS value`."""
        return PredicateExpr(
            self.target_alias, self.field_name, "contains", substring, model_class=self.model_class
        )

    def count(self) -> AggregationExpr:
        """Returns a `COUNT(alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "count", model_class=self.model_class
        )

    def avg(self) -> AggregationExpr:
        """Returns an `AVG(alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "avg", model_class=self.model_class
        )

    def sum(self) -> AggregationExpr:
        """Returns a `SUM(alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "sum", model_class=self.model_class
        )

    def min(self) -> AggregationExpr:
        """Returns a `MIN(alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "min", model_class=self.model_class
        )

    def max(self) -> AggregationExpr:
        """Returns a `MAX(alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "max", model_class=self.model_class
        )

    def collect(self) -> AggregationExpr:
        """Returns a `COLLECT(alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "collect", model_class=self.model_class
        )

    def count_distinct(self) -> AggregationExpr:
        """Returns a `COUNT(DISTINCT alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "count_distinct", model_class=self.model_class
        )

    def collect_distinct(self) -> AggregationExpr:
        """Returns a `COLLECT(DISTINCT alias.prop)` aggregation expression."""
        return AggregationExpr(
            self.target_alias, self.field_name, "collect_distinct", model_class=self.model_class
        )

    def distance_to(self, other: Any) -> FunctionExpr:
        """Creates a spatial distance expression `point.distance(self, other)`.

        Args:
            other: A Point, BoundField, or Expression.

        Returns:
            FunctionExpr representing the spatial distance expression.
        """
        return FunctionExpr("point.distance", [self, to_expression(other)])


class AliasProxy(Generic[_M]):
    """Typed query variable proxy bound to a model class and query alias.

    Supports strictly typed indexed expressions (``p[Person.age] > 18``) and
    ergonomic attribute access (``p.age > 18``).
    """

    def __init__(self, model_cls: type[_M], alias_name: str | None = None) -> None:
        self._model_cls = model_cls
        is_rel = isinstance(model_cls, type) and issubclass(model_cls, Relationship)
        if is_rel:
            base = (
                getattr(model_cls, "_cached_type", None)
                or getattr(model_cls, "__type__", None)
                or model_cls.__name__.upper()
            )
        else:
            cached_lbl = getattr(model_cls, "_cached_label", None)
            labels = getattr(model_cls, "__labels__", None)
            base = cached_lbl or (labels[0] if labels else model_cls.__name__)
        self._alias_is_explicit = bool(alias_name)
        self._alias = alias_name if alias_name else _get_next_alias(base)
        self._bound_fields: dict[str, BoundField[Any]] = {}

    @property
    def alias(self) -> str:
        """Returns the query variable alias string."""
        return self._alias

    @property
    def labels(self) -> list[str]:
        """Returns the node labels for the proxied model."""
        lbls = getattr(self._model_cls, "__labels__", None)
        if lbls:
            return list(lbls)
        cached = getattr(self._model_cls, "_cached_labels", None)
        if cached:
            return list(cached)
        return [self._model_cls.__name__]

    @property
    def edge_type(self) -> str:
        """Returns the relationship type for the proxied relationship model."""
        return (
            getattr(self._model_cls, "_cached_type", None)
            or getattr(self._model_cls, "__type__", None)
            or self._model_cls.__name__.upper()
        )

    def count(self) -> AggregationExpr:
        """Returns a `COUNT(alias)` aggregation expression."""
        return AggregationExpr(self._alias, "*", "count")

    def project(
        self,
        *props: str,
        all_properties: bool = False,
        **computed: _MapValue,
    ) -> MapProjectionExpr:
        """Builds a map projection over this alias: ``alias {.prop, .*, key: expr}``."""
        return MapProjectionExpr(self, props, all_properties, computed)

    def __getitem__(self, field: BoundField[_T]) -> BoundField[_T]:
        """Binds a class-level ``Model.field`` expression to this proxy's alias."""
        field_model = getattr(field, "model_class", None)
        if isinstance(field_model, type) and not issubclass(self._model_cls, field_model):
            raise ValueError(
                f"Cannot bind '{field_model.__name__}.{getattr(field, 'field_name', '?')}' "
                f"to an alias of '{self._model_cls.__name__}': the field belongs to a "
                f"different model."
            )
        if isinstance(field, BoundField):
            field_name = field.field_name
        else:
            field_name = getattr(field, "name", None) or ""
        return BoundField(self._alias, field_name, model_class=self._model_cls)

    def __getattr__(self, name: str) -> BoundField[Any]:
        """Dynamically resolves declared properties into BoundField descriptors."""
        if name.startswith("_"):
            raise AttributeError(name)
        schema_fields = getattr(self._model_cls, "_schema_fields", None)
        field_desc = None
        if schema_fields:
            if name not in schema_fields:
                matches = difflib.get_close_matches(name, schema_fields.keys(), n=1, cutoff=0.6)
                suggestion = f". Did you mean '{matches[0]}'?" if matches else ""
                raise AttributeError(
                    f"'{self._model_cls.__name__}' has no property '{name}'{suggestion}"
                )
            field_desc = schema_fields[name]
        if name not in self._bound_fields:
            field_name = getattr(field_desc, "name", None) or name
            self._bound_fields[name] = BoundField(
                self._alias, field_name, model_class=self._model_cls
            )
        return self._bound_fields[name]

    def __repr__(self) -> str:
        return f"AliasProxy({self._model_cls.__name__}, {self._alias!r})"


def alias(model: type[_M], name: str | None = None) -> AliasProxy[_M]:
    """Creates a typed query alias proxy for ``model`` (``alias(Person, "p")``)."""
    return AliasProxy(model, name)


class _AliasFactory(Generic[_M]):
    """Class-level callable returned by ``Model.alias``."""

    def __init__(self, model_cls: type[_M]) -> None:
        self._model_cls = model_cls

    def __call__(self, name: str | None = None) -> AliasProxy[_M]:
        return AliasProxy(self._model_cls, name)


class _AliasDescriptor:
    """Exposes ``Model.alias(name)`` on classes and ``entity.alias`` on instances."""

    @overload
    def __get__(self, instance: None, owner: type[_M]) -> _AliasFactory[_M]: ...

    @overload
    def __get__(self, instance: object, owner: type[Any] | None = None) -> str: ...

    def __get__(self, instance: Any, owner: type[Any] | None = None) -> Any:
        if instance is None:
            assert owner is not None
            return _AliasFactory(owner)
        return instance._alias


class PredicateExpr(BinaryExpr):
    """Container for AST predicate conditions.

    Attributes:
        target: Variable alias of the entity.
        field: Property name.
        op: Comparison operator string ('eq', 'gt', 'gte', 'lt', 'lte', 'contains').
        value: Right-hand side literal comparison value.
    """

    def __init__(
        self,
        target: str,
        field: str,
        op: str,
        value: Any,
        model_class: type | None = None,
    ) -> None:
        """Initializes a PredicateExpr.

        Args:
            target: Entity variable alias.
            field: Property name.
            op: Operator string.
            value: Right-hand comparison value.
            model_class: Optional owning model class for class-level resolution.
        """
        self.target = target
        self.target_alias = target
        self.field = field
        self.field_name = field
        self.op = op
        self.value = value
        self.model_class = model_class
        super().__init__(PropExpr(target, field, model_class=model_class), op, to_expression(value))

    def to_spec(self) -> tuple[str, str, Any, Any]:
        """Converts to native AST binary expression tuple."""
        _validate_utf8_string(self.target, "Predicate target")
        _validate_utf8_string(self.field, "Predicate property")
        _validate_utf8_string(self.op, "Predicate operator")
        return (
            "bin",
            self.op,
            ("prop", self.target, self.field),
            to_expression(self.value).to_spec(),
        )

    def __repr__(self) -> str:
        tgt = self.target or (self.model_class.__name__ if self.model_class else "")
        if tgt:
            return f"({tgt}.{self.field} {self.op} {self.value!r})"
        return f"(.{self.field} {self.op} {self.value!r})"

    def __bool__(self) -> bool:
        """Explicitly disallows evaluating a PredicateExpr in a boolean context."""
        raise TypeError(
            f"Evaluating a PredicateExpr ('{self.target}.{self.field} {self.op} {self.value!r}') in a boolean context "
            "(e.g. 'if node.prop == val:' or 'expr and expr') is not supported. "
            "To filter queries, pass this predicate to Query.where(...). "
            f"To check an in-memory property value, use entity.get('{self.field}') == {self.value!r}."
        )


def _model_identity(model: type[Any]) -> str:
    """Returns the stable native schema identity for a model class.

    The identity combines the defining module and qualified class name, so two
    models with the same class name in different modules stay distinct.
    """
    module = str(getattr(model, "__module__", "") or "")
    qualname = str(getattr(model, "__qualname__", None) or getattr(model, "__name__", ""))
    return f"{module}.{qualname}" if module else qualname


_MODEL_CLASSES_BY_ID: weakref.WeakValueDictionary[str, type[Any]] = weakref.WeakValueDictionary()
_MODEL_CLASSES_LOCK = threading.RLock()


def _register_model_by_identity(model: type[Any]) -> None:
    """Records a Node or Relationship model class under its stable schema identity."""
    with _MODEL_CLASSES_LOCK:
        _MODEL_CLASSES_BY_ID[_model_identity(model)] = model


def _resolve_model_by_identity(model_id: str | None, name: str | None = None) -> type[Any] | None:
    """Resolves a registered Node or Relationship model class from a binding identity."""
    with _MODEL_CLASSES_LOCK:
        if model_id:
            found = _MODEL_CLASSES_BY_ID.get(model_id)
            if found is not None:
                return found
        if name:
            matches = [cls for cls in _MODEL_CLASSES_BY_ID.values() if cls.__name__ == name]
            if len(matches) == 1:
                return matches[0]
    return None


def _canonical_element_id(element_id: str | None, raw_id: int | str | None) -> str | None:
    """Normalizes native element IDs across Bolt, FalkorDB, and Apache AGE."""
    if element_id is not None:
        return element_id
    if raw_id is not None:
        return str(raw_id)
    return None


def _check_stale_model_binding(node: Node) -> None:
    """Raises STALE_MODEL_BINDING when a hydrated node lost required model labels."""
    loaded = getattr(node, "_loaded_labels", None)
    if loaded is None:
        return
    required = set(type(node).class_labels)
    if not required.issubset(loaded):
        missing = sorted(required - loaded)
        raise VoyagerError(
            f"{type(node).__name__} has a stale model binding: loaded labels "
            f"{sorted(loaded)} are missing required label(s) {missing}.",
            code="STALE_MODEL_BINDING",
            context={
                "model": type(node).__name__,
                "required_labels": sorted(required),
                "loaded_labels": sorted(loaded),
                "missing_labels": missing,
            },
        )


_NATIVE_KEY_CACHE_MISS = object()
_NATIVE_KEY_CACHE_ATTR = "_native_key_cache"


def _native_key_cache(model: type[Any]) -> dict[str, Any]:
    """Returns this model class's own native key cache, creating it on first use.

    The cache lives directly on the class (``cls.__dict__``) so a subclass never
    reuses a parent's cached answers.
    """
    cache = model.__dict__.get(_NATIVE_KEY_CACHE_ATTR)
    if cache is None:
        cache = {"primary_key": _NATIVE_KEY_CACHE_MISS, "merge_keys": {}}
        setattr(model, _NATIVE_KEY_CACHE_ATTR, cache)
    return cache


def _invalidate_native_key_cache(model: type[Any]) -> None:
    """Drops cached native key answers for a model class after re-registration."""
    if _NATIVE_KEY_CACHE_ATTR in model.__dict__:
        delattr(model, _NATIVE_KEY_CACHE_ATTR)


def _ensure_model_registered(model: type[Any], registry: Any) -> str | None:
    """Ensures the model has a native schema entry and returns its identity."""
    register_schema = getattr(model, "register_schema", None)
    if not callable(register_schema):
        return None
    identity = _model_identity(model)
    if not registry.has_node(identity) and not registry.has_relationship(identity):
        register_schema()
    return identity


def get_primary_key_field(model: type[Any]) -> str | None:
    """Returns the primary key property name for a model, if any.

    Primary keys are declared with ``Field(primary_key=True)``. The decision is
    made by the native schema registry from the field descriptors; this helper
    only maps a model class to its native schema identity.

    Args:
        model: Node or Relationship model class to inspect.

    Returns:
        The primary key property name, or None when the model declares no
        primary key or has no registered native schema.
    """
    if NativeSchemaRegistry is None:
        return None
    cache = _native_key_cache(model)
    cached = cache["primary_key"]
    if cached is not _NATIVE_KEY_CACHE_MISS:
        return cached
    registry = NativeSchemaRegistry.global_registry()
    identity = _ensure_model_registered(model, registry)
    if identity is None:
        return None
    value = registry.primary_key_for(identity)
    cache["primary_key"] = value
    return value


def _require_write_key_field(
    model: type[Any], key_field: str | None, *, layer: str = "write"
) -> str:
    """Returns the property used to match a model write, or raises a coded error.

    An explicit ``key_field`` is always trusted. Otherwise the declared primary
    key wins, then an ``id`` field (whether declared as an attribute or a
    database property name). A model with neither cannot be written with a
    ``MERGE``: raising here avoids a raw engine error about a property that the
    model never declared, and avoids a silent no-op in ``flush()``.
    """
    if key_field is not None:
        return key_field
    primary_key = get_primary_key_field(model)
    resolved = primary_key or "id"
    if primary_key is not None:
        return resolved
    schema = getattr(model, "_schema_fields", {})
    if any(
        attr == resolved or _db_property_name(field_desc, attr) == resolved
        for attr, field_desc in schema.items()
    ):
        return resolved
    raise VoyagerError(
        f"Cannot write {model.__name__}: the model declares no primary key and has no "
        f"'{resolved}' property. Declare one with Field(primary_key=True) or pass "
        "key_field=... explicitly.",
        code="MISSING_FIELD",
        context={"model": model.__name__, "key_field": resolved, "layer": layer},
    )


def _native_merge_key_fields(
    model: type[Any],
    supplied: list[str],
    defaulted: set[str],
) -> list[str]:
    """Delegates MERGE key resolution to the native schema registry."""
    if NativeSchemaRegistry is None:
        raise RuntimeError("NativeSchemaRegistry is required to resolve MERGE keys")
    cache = _native_key_cache(model)
    cache_key = (tuple(supplied), tuple(sorted(defaulted)))
    cached = cache["merge_keys"].get(cache_key)
    if cached is not None:
        return list(cached)
    registry = NativeSchemaRegistry.global_registry()
    identity = _ensure_model_registered(model, registry)
    if identity is None:
        raise RuntimeError(f"{model!r} is not a registrable graph model")
    key_fields = registry.merge_key_for(identity, supplied, list(defaulted))
    if key_fields is None:
        raise RuntimeError(f"No native schema registered for model '{identity}'")
    cache["merge_keys"][cache_key] = tuple(key_fields)
    return list(key_fields)


def _annotation_namespaces(cls: Any) -> tuple[dict[str, Any], dict[str, Any]]:
    """Builds the globals and locals namespaces used to evaluate annotations on ``cls``."""
    module_name = getattr(cls, "__module__", None)
    module = sys.modules.get(module_name) if module_name else None
    globals_ns: dict[str, Any] = (
        getattr(module, "__dict__", {"__builtins__": builtins})
        if module is not None
        else {"__builtins__": builtins}
    )

    locals_ns: dict[str, Any] = {}
    for param in getattr(cls, "__type_params__", ()):
        locals_ns[param.__name__] = param
    for key, value in vars(cls).items():
        if not (key.startswith("__") and key.endswith("__")) and not isinstance(
            value, (Mapped, RelationshipDescriptor)
        ):
            locals_ns[key] = value
    cls_name = getattr(cls, "__name__", None)
    if isinstance(cls_name, str) and cls_name and cls_name not in locals_ns:
        locals_ns[cls_name] = cls
    return globals_ns, locals_ns


def _eval_annotation_str(
    text: str,
    globals_ns: dict[str, Any],
    locals_ns: dict[str, Any],
) -> Any:
    """Evaluates a single string annotation, unwrapping one quoted forward reference."""
    evaluated = eval(text, globals_ns, locals_ns)
    if isinstance(evaluated, str):
        if evaluated in _BUILTIN_TYPES:
            return _BUILTIN_TYPES[evaluated]
        return eval(evaluated, globals_ns, locals_ns)
    return evaluated


def _evaluate_annotation(
    cls: Any,
    annotation: Any,
    *,
    attr_name: str | None = None,
    globals_ns: dict[str, Any] | None = None,
    locals_ns: dict[str, Any] | None = None,
) -> Any:
    """Resolves one annotation in the class's module and class namespace without failing its siblings.

    ``inspect.get_annotations(..., eval_str=True)`` evaluates a whole class at once, so a
    single unimported name leaves every annotation as a raw string. Each annotation is
    evaluated here independently using the model's module globals and class namespace.
    When an annotation cannot be resolved, a ``UserWarning`` naming the class and field is
    emitted and ``typing.Any`` is returned as the fallback type.

    Args:
        cls: Class whose module and class namespace are used for name resolution.
        annotation: Raw annotation, usually a string under ``from __future__ import annotations``.
        attr_name: Optional field attribute name included in the warning message.
        globals_ns: Optional precomputed module globals mapping for ``cls``.
        locals_ns: Optional precomputed class locals mapping for ``cls``.

    Returns:
        The evaluated annotation, or ``typing.Any`` when it cannot be resolved.
    """
    if not isinstance(annotation, str):
        return annotation
    if globals_ns is None or locals_ns is None:
        computed_globals, computed_locals = _annotation_namespaces(cls)
        if globals_ns is None:
            globals_ns = computed_globals
        if locals_ns is None:
            locals_ns = computed_locals

    try:
        return _eval_annotation_str(annotation, globals_ns, locals_ns)
    except Exception as exc:
        if annotation in _BUILTIN_TYPES:
            return _BUILTIN_TYPES[annotation]
        target = f"{cls.__name__}.{attr_name}" if attr_name else cls.__name__
        emit_warning(
            "UNRESOLVED_TYPE_ANNOTATION",
            f"Could not resolve type annotation {annotation!r} for {target}; "
            f"falling back to Any ({exc})",
            category=VoyagerSchemaWarning,
            cause="Forward reference or local type was not visible in module globals/locals",
            fix="Import or define the referenced type at module scope",
            stacklevel=5,
        )
        return Any


def _string_annotation_is_nullable(annotation: str) -> bool:
    """Infers nullability from an annotation string that could not be resolved.

    A union containing ``None`` is nullable; a string that evaluates against builtins to a
    concrete annotation (such as ``"str"`` or ``"list[str]"``) is not. Anything else is
    treated as unknown and therefore nullable (fail-open).

    Args:
        annotation: Raw annotation text.

    Returns:
        True when the annotation is or may be nullable, False for a known concrete type.
    """
    text = annotation.strip()
    while len(text) >= 2 and text[0] == text[-1] and text[0] in "'\"":
        text = text[1:-1].strip()
    if not text:
        return True
    if re.search(r"\bNone\b", text):
        return True
    holder = type("_AnnotationHolder", (), {"__module__": "builtins"})
    holder.__annotations__ = {"value": text}
    try:
        evaluated = inspect.get_annotations(holder, eval_str=True)["value"]
    except Exception:
        return True
    if isinstance(evaluated, str):
        return True
    return _annotation_is_nullable(evaluated)


def _annotation_is_nullable(annotation: Any) -> bool:
    """Infers nullability from a Python type annotation.

    Args:
        annotation: Resolved annotation (or an unresolvable string).

    Returns:
        True for no annotation, ``Any``, unresolvable annotations, and unions containing
        ``None`` (including inside ``Annotated``); False for every other concrete annotation.
    """
    if annotation is None or annotation is inspect.Parameter.empty or annotation is typing.Any:
        return True
    if isinstance(annotation, str):
        return _string_annotation_is_nullable(annotation)
    origin = typing.get_origin(annotation)
    if origin is typing.Annotated:
        args = typing.get_args(annotation)
        return _annotation_is_nullable(args[0]) if args else True
    if annotation is type(None):
        return True
    if origin is typing.Union or (hasattr(types, "UnionType") and origin is types.UnionType):
        return any(arg is type(None) for arg in typing.get_args(annotation))
    return False


def _resolve_field_nullability(field: Mapped[Any]) -> None:
    """Resolves ``Mapped.nullable`` from the primary-key flag, explicit value, or annotation.

    Primary keys are always non-nullable. An explicit ``nullable=True``/``False`` wins over
    the annotation. Otherwise the stored ``type_annotation`` decides, failing open to True.

    Args:
        field: Field descriptor already bound to its declaration annotation.
    """
    if field.primary_key:
        field.nullable = False
    elif field.nullable_explicit is not None:
        field.nullable = field.nullable_explicit
    else:
        field.nullable = _annotation_is_nullable(field.type_annotation)


def _process_type_annotations(cls: Any) -> dict[str, Mapped[Any]]:
    """Extracts type annotations and injects Mapped field descriptors automatically.

    Each field annotation is evaluated independently in the model's module and
    class namespaces. Any annotation that cannot be evaluated emits a
    ``UserWarning`` naming the class and field (once per class/field) and falls
    back to ``typing.Any``.

    Args:
        cls: Class to inspect.

    Returns:
        Dictionary mapping field attribute names to Mapped descriptors.
    """
    if "_annotations_processed" in cls.__dict__:
        return cast(dict[str, Mapped[Any]], cls.__dict__.get("_schema_fields", {}))

    fields_map: dict[str, Mapped[Any]] = {}

    # Inherit schema fields from base classes in MRO
    for base in reversed(cls.__mro__):
        if hasattr(base, "_schema_fields") and isinstance(base._schema_fields, dict):
            fields_map.update(base._schema_fields)

    globals_ns, locals_ns = _annotation_namespaces(cls)
    raw_annotations = inspect.get_annotations(cls, eval_str=False)

    for attr_name, raw_hint in raw_annotations.items():
        if attr_name.startswith("_"):
            continue

        # ``getattr_static`` avoids triggering ``Mapped.__get__`` (which now
        # returns a ``BoundField`` on class access) so the descriptor itself is
        # what gets inspected and reused.
        try:
            existing_val = inspect.getattr_static(cls, attr_name, _MISSING_CLASS_ATTR)
        except AttributeError:
            existing_val = _MISSING_CLASS_ATTR
        if isinstance(existing_val, RelationshipDescriptor):
            existing_val._set_owner(cls, attr_name)
            continue
        if not isinstance(existing_val, Mapped) and inspect.isroutine(existing_val):
            continue

        type_hint = _evaluate_annotation(
            cls,
            raw_hint,
            attr_name=attr_name,
            globals_ns=globals_ns,
            locals_ns=locals_ns,
        )
        type_hint = _unwrap_mapped_annotation(type_hint)
        if isinstance(type_hint, typing.ForwardRef):
            type_hint = _evaluate_annotation(
                cls,
                type_hint.__forward_arg__,
                attr_name=attr_name,
                globals_ns=globals_ns,
                locals_ns=locals_ns,
            )
        if isinstance(type_hint, str) and type_hint in _BUILTIN_TYPES:
            type_hint = _BUILTIN_TYPES[type_hint]

        if isinstance(existing_val, Mapped):
            if attr_name not in cls.__dict__:
                # The annotation overrides an inherited descriptor for this
                # subclass; clone it so re-inference cannot change the base.
                existing_val = copy.copy(existing_val)
                setattr(cls, attr_name, existing_val)
            existing_val.type_annotation = type_hint
            existing_val.attr_name = attr_name
            if existing_val.name is None:
                existing_val.name = attr_name
            fields_map[attr_name] = existing_val
        else:
            field_desc: Mapped[Any] = Mapped(
                default=... if existing_val is _MISSING_CLASS_ATTR else existing_val,
                name=attr_name,
                type_annotation=type_hint,
            )
            field_desc.attr_name = attr_name
            setattr(cls, attr_name, field_desc)
            fields_map[attr_name] = field_desc

    # Discover any explicit Mapped descriptors defined without type annotations
    for attr_name in dir(cls):
        if attr_name.startswith("_") or attr_name in fields_map:
            continue
        try:
            val = inspect.getattr_static(cls, attr_name, None)
        except AttributeError:
            continue
        if isinstance(val, Mapped):
            val.attr_name = attr_name
            if val.name is None:
                val.name = attr_name
            fields_map[attr_name] = val

    for attr_name, field_desc in fields_map.items():
        _resolve_field_nullability(field_desc)
        # Inherited descriptors are shared with their base class; never rewrite
        # their owner, otherwise the last defined subclass wins and
        # ``Animal.name`` would resolve as ``Cat``. Class-level access passes
        # the accessed owner to ``Mapped.__get__`` instead.
        if cls.__dict__.get(attr_name) is field_desc or field_desc._owner is None:
            field_desc._owner = cls

    for attr_name, field_desc in fields_map.items():
        _validate_field_declaration(cls, attr_name, field_desc)

    cls._schema_fields = fields_map
    cls._annotations_processed = True
    return fields_map


def _apply_field_defaults(
    values: dict[str, Any],
    schema: dict[str, Mapped[Any]],
) -> set[str]:
    """Fills in declared defaults for fields absent from ``values``.

    Explicitly supplied keys, including ones mapped to ``None``, are never
    overwritten. A ``default_factory`` is invoked once per call so every
    instance or bulk record receives an independent default value.

    Args:
        values: Mutable property mapping to complete in place.
        schema: Field descriptors keyed by model attribute name.

    Returns:
        Names of the fields that were filled from a declared default.
    """
    defaulted: set[str] = set()
    for attr_name, field in schema.items():
        if attr_name in values or not field.has_default:
            continue
        values[attr_name] = field.resolve_default()
        defaulted.add(attr_name)
    return defaulted


def _resolve_declared_labels(cls: type) -> list[str] | None:
    """Resolves labels declared directly in a class body.

    ``__label__ = "X"`` is accepted as the single-label form of
    ``__labels__ = ["X"]``. When both are declared, they must agree on the
    primary label (``__labels__[0]``). Inherited attributes are ignored; only
    the class's own ``__dict__`` is inspected.

    Args:
        cls: The class whose declared labels should be resolved.

    Returns:
        The declared label list, or ``None`` when the class declares neither
        ``__label__`` nor a non-empty ``__labels__``.

    Raises:
        TypeError: If ``__label__`` is not a non-empty string, or if both
            attributes are declared with different primary labels.
    """
    if "__label__" not in cls.__dict__ and "__labels__" not in cls.__dict__:
        return None

    has_label = "__label__" in cls.__dict__
    declared_label = cls.__dict__.get("__label__")
    declared_labels = cls.__dict__.get("__labels__")

    if has_label and (not isinstance(declared_label, str) or not declared_label):
        raise TypeError(
            f"'{cls.__name__}.__label__' must be a non-empty string, got {declared_label!r}."
        )

    if has_label and declared_labels and declared_label != declared_labels[0]:
        raise TypeError(
            f"'{cls.__name__}' sets both __label__={declared_label!r} and "
            f"__labels__={list(declared_labels)!r}, but __label__ must equal "
            f"__labels__[0] ({declared_labels[0]!r}). Declare only one, or make "
            "__label__ match the first entry of __labels__."
        )

    if declared_labels:
        return list(declared_labels)
    if has_label:
        return [cast(str, declared_label)]
    return None


def _resolve_declared_type(cls: type) -> str | None:
    """Resolves a relationship type declared directly in a class body.

    Args:
        cls: The class whose own ``__type__`` attribute should be resolved.

    Returns:
        The declared relationship type string, or ``None`` when the class does
        not declare ``__type__`` in its own body.

    Raises:
        TypeError: If ``__type__`` is not a non-empty string.
    """
    if "__type__" not in cls.__dict__:
        return None
    declared_type = cls.__dict__.get("__type__")
    if not isinstance(declared_type, str) or not declared_type:
        raise TypeError(
            f"'{cls.__name__}.__type__' must be a non-empty string, got {declared_type!r}."
        )
    return declared_type


class _ClassLabelsDescriptor:
    """Read-only descriptor exposing a Node model's declared labels as a tuple."""

    def __get__(self, instance: object, owner: type[Node] | None = None) -> tuple[str, ...]:
        cls = owner if owner is not None else type(instance)
        declared = getattr(cls, "__labels__", None)
        if declared:
            return tuple(str(lbl) for lbl in declared)
        if cls is Node:
            return ()
        cached = getattr(cls, "_cached_labels", None)
        if cached:
            return tuple(str(lbl) for lbl in cached)
        return (cls.__name__,)


class _StorageLabelDescriptor:
    """Read-only descriptor exposing a Node model's storage label (first declared label)."""

    def __get__(self, instance: object, owner: type[Node] | None = None) -> str:
        cls = owner if owner is not None else type(instance)
        declared = getattr(cls, "__labels__", None)
        if declared:
            return str(declared[0])
        cached = getattr(cls, "_cached_label", None)
        if cached and cls is not Node:
            return str(cached)
        return cls.__name__


@dataclass_transform(kw_only_default=True, field_specifiers=(Field, VectorProperty))
class Node:
    """Base class for Voyager OGM Graph Node Entities.

    Can be directly subclassed or automatically injected via the `@node` decorator.

    Attributes:
        __labels__: Class-level list of graph database labels. A class may instead
            declare the single-label alias ``__label__ = "X"``, which is equivalent
            to ``__labels__ = ["X"]``. Declaring both is allowed only when
            ``__label__`` equals ``__labels__[0]``.
        _schema_fields: Dictionary of property field descriptors for schema reflection.

    Example:
        >>> class Developer(Node, label=["Person", "Engineer"]):
        ...     name: str
        ...     age: int
        >>> class Film(Node):
        ...     __label__ = "Movie"
        ...     title: str
    """

    __labels__: ClassVar[list[str]] = []
    __description__: ClassVar[str | None] = None
    _schema_fields: ClassVar[dict[str, Mapped[Any]]] = {}
    _schema_relationships: ClassVar[dict[str, RelationshipDescriptor[Any]]] = {}
    _cached_labels: ClassVar[list[str]] = ["Node"]
    _cached_label: ClassVar[str] = "Node"
    class_labels = _ClassLabelsDescriptor()
    storage_label = _StorageLabelDescriptor()

    def __init_subclass__(
        cls,
        label: str | list[str] | None = None,
        labels: list[str] | None = None,
        **kwargs: Any,
    ) -> None:
        """Initializes Node subclass metadata and labels.

        Args:
            label: Optional custom label or list of labels.
            labels: Optional custom label list (synonym for label).
            **kwargs: Extra keyword arguments passed to super.

        Note:
            Precedence for the effective labels is: an explicit ``label``/
            ``labels`` keyword, then a class-body ``__label__`` or ``__labels__``
            declaration, then the class name. A ``@node("X")`` decorator argument
            is explicit at the use site and therefore overrides class-body
            declarations.
        """
        super().__init_subclass__(**kwargs)
        declared_labels = _resolve_declared_labels(cls)
        lbl = label if label is not None else labels
        if isinstance(lbl, str):
            cls.__labels__ = [lbl]
        elif isinstance(lbl, list):
            cls.__labels__ = list(lbl)
        elif declared_labels:
            cls.__labels__ = declared_labels
        elif "__labels__" not in cls.__dict__ or not cls.__labels__:
            cls.__labels__ = [cls.__name__]

        cls._cached_labels = list(cls.__labels__)
        cls._cached_label = cls.__labels__[0] if cls.__labels__ else cls.__name__
        _process_type_annotations(cls)
        collect_relationship_descriptors(cls)
        register_model_class(cls)
        _register_model_by_identity(cls)
        cls.register_schema()

    @classmethod
    def register_schema(cls, registry: Any = None) -> None:
        """Registers this Node model's schema into the NativeSchemaRegistry.

        The entry is keyed by the model's module-qualified identity, so models
        with the same class name in different modules stay separate. The native
        registry derives the primary key from the declared field descriptors.

        Args:
            registry: Optional NativeSchemaRegistry instance. If None, registers
                in the shared global registry (NativeSchemaRegistry.global_registry()).
        """
        if NativeSchemaRegistry is None:
            return
        _invalidate_native_key_cache(cls)
        try:
            reg = registry if registry is not None else NativeSchemaRegistry.global_registry()
            name = cls.__name__
            labels = list(getattr(cls, "__labels__", [name]))
            fields = getattr(cls, "_schema_fields", {})
            model_id = _model_identity(cls)
            fulltext_indexes = getattr(cls, "__fulltext_indexes__", None)
            ft_list = None
            if fulltext_indexes is not None:
                ft_list = [
                    ft.to_dict() if hasattr(ft, "to_dict") else ft for ft in fulltext_indexes
                ]
            description = cls.__dict__.get("__description__", None)
            declarations = [
                declaration.to_declaration()
                for declaration in getattr(cls, "_schema_relationships", {}).values()
            ]
            register_with_identity = getattr(reg, "register_node_with_identity", None)
            if callable(register_with_identity):
                register_with_identity(
                    model_id,
                    name,
                    labels,
                    fields,
                    ft_list,
                    description=description,
                )
                registered_id = model_id
            else:
                reg.register_node(
                    name,
                    labels,
                    fields,
                    None,
                    ft_list,
                    description=description,
                )
                registered_id = name
            register_declarations = getattr(reg, "register_relationship_declarations", None)
            if declarations and callable(register_declarations):
                register_declarations(registered_id, declarations)
        except Exception as e:
            logger.warning("Failed to register schema for node model %s: %s", cls.__name__, e)
            raise

    @classmethod
    def from_graph_node(cls, node: GraphNode) -> Self:
        """Hydrates an instance of this Node model from a returned :class:`GraphNode`.

        Validates that every label declared by the model is present on ``node.labels``,
        verifies that all required non-nullable fields without defaults are supplied,
        maps database property names (``Field(name=...)``) back to Python attributes,
        and hydrates/validates field values.

        Args:
            node: Returned :class:`GraphNode` entity.

        Returns:
            A populated instance of ``cls``.

        Raises:
            TypeError: If called directly on :class:`Node` or if ``node`` is not a :class:`GraphNode`.
            SchemaValidationError: On label mismatch or missing/null required fields.
        """
        if cls is Node:
            raise TypeError("Node.from_graph_node() must be called on a Node model subclass")
        if not isinstance(node, GraphNode):
            raise TypeError(f"Expected GraphNode, got {type(node).__name__}")
        expected_labels = set(getattr(cls, "__labels__", ()) or (cls.__name__,))
        if not expected_labels.issubset(node.labels):
            raise SchemaValidationError(
                f"Label mismatch for {cls.__name__}: expected {sorted(expected_labels)}, "
                f"got {sorted(node.labels)}",
                code="SCHEMA_VALIDATION_ERROR",
                context={
                    "model": cls.__name__,
                    "expected_labels": sorted(expected_labels),
                    "actual_labels": sorted(node.labels),
                },
            )
        _validate_entity_required_fields(cls, node.properties)
        instance = cls(**dict(node.properties))
        instance._element_id = node.element_id
        instance._raw_id = node.id
        instance._loaded_labels = frozenset(node.labels)
        return instance

    @classmethod
    def to_json_schema(cls) -> dict[str, Any]:
        """Returns a JSON Schema (draft 2020-12) document for this model's properties.

        Properties are keyed by Python attribute name (the keyword arguments
        the model constructor takes). Mapping rules:

        - ``str`` -> ``string``, ``int`` -> ``integer``, ``float`` -> ``number``,
          ``bool`` -> ``boolean``; ``datetime``/``date``/``time``/``timedelta`` ->
          ``string`` with format ``date-time``/``date``/``time``/``duration``;
          ``list[T]`` -> ``array`` of ``T``; ``dict[str, T]`` -> ``object``;
          ``Point`` -> ``object`` with numeric ``x``/``y``; ``Literal`` and
          ``Enum`` -> ``enum``; unions -> ``anyOf``; unknown types -> ``{}``.
        - A nullable field also accepts ``null``. Nullability is inferred from the
          annotation (``str | None`` / ``Optional[str]`` are nullable, ``str`` is not)
          unless ``Field(nullable=...)`` says otherwise.
        - ``required`` lists fields that are not nullable and have no default
          or ``default_factory``; graph properties may otherwise be absent.
        - ``default`` is emitted only for a plain JSON-representable default; a
          ``default_factory`` is never called.
        - ``Field`` value constraints come from ``Mapped.to_json_schema_constraints``
          and a ``VectorProperty`` fixes ``minItems``/``maxItems`` to its dimensions.
        - ``additionalProperties`` is ``False``: the document describes the
          declared properties only.

        Returns:
            A JSON-serialisable JSON Schema document.

        Example:
            >>> Person.to_json_schema()["properties"]["age"]
            {'type': ['integer', 'null'], 'minimum': 0}
        """
        from voyager_ogm.schema_export import model_json_schema

        return model_json_schema(cls)

    @classmethod
    def fulltext_search(
        cls,
        query_string: str,
        *,
        yield_node: str = "node",
        yield_score: str = "score",
        dialect: str = "cypher",
    ) -> Any:
        """Starts a fluent Query full-text search against this model's full-text index.

        Note:
            Model-level search methods default to ``dialect='cypher'``. When executing via an active
            session against Memgraph or FalkorDB, prefer ``session.text_search(Model, ...)``, which
            automatically inherits the session's active dialect, or pass ``dialect='memgraph'`` /
            ``dialect='falkordb'`` explicitly.

        Args:
            query_string: Full-text search term or expression (e.g. 'search phrase').
            yield_node: Yielded variable alias for the matched entity (default: 'node').
            yield_score: Yielded variable alias for the relevance score (default: 'score').
            dialect: Query dialect ('cypher', 'memgraph', 'falkordb', etc.). Defaults to 'cypher'.

        Returns:
            Fluent Query instance chained with the search procedure and yield clause.
        """
        from voyager_ogm.query import Query

        return Query.fulltext_search(
            cls,
            query_string,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=dialect,
        )

    text_search = fulltext_search

    @classmethod
    def vector_search(
        cls,
        query_vector: list[float],
        k: int = 10,
        *,
        yield_node: str = "node",
        yield_score: str = "score",
        dialect: str = "cypher",
    ) -> Any:
        """Starts a fluent Query vector search against this model's vector property.

        Note:
            Model-level search methods default to ``dialect='cypher'``. When executing via an active
            session against Memgraph, prefer ``session.vector_search(Model, ...)``, which automatically
            inherits the session's active dialect, or pass ``dialect='memgraph'`` explicitly.

        Args:
            query_vector: Dense embedding vector to query with (list of floats).
            k: Top-k nearest neighbors to retrieve (default: 10).
            yield_node: Yielded variable alias for the matched entity node (default: 'node').
            yield_score: Yielded variable alias for the similarity score (default: 'score').
            dialect: Query dialect ('cypher', 'memgraph', etc.). Defaults to 'cypher'.

        Returns:
            Fluent Query instance chained with the vector search procedure call and yield clause.
        """
        from voyager_ogm.query import Query

        return Query.vector_search(
            cls,
            query_vector,
            k=k,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=dialect,
        )

    def __init__(self, *args: Any, **values: Any) -> None:
        """Instantiates a Node entity with property keyword arguments.

        Passing a positional alias string (``Person("p")``) or ``alias=...`` is
        deprecated; use ``Person.alias("p")`` or ``alias(Person, "p")`` for query
        aliasing instead.
        """
        alias_kw = values.pop("alias", None)
        if len(args) > 1:
            raise TypeError(
                f"{type(self).__name__}() takes keyword arguments for fields "
                f"(or at most 1 deprecated alias argument), got {len(args)} positional arguments"
            )
        if len(args) == 1:
            pos_arg = args[0]
            if pos_arg is not None and not isinstance(pos_arg, str):
                raise TypeError(
                    f"{type(self).__name__}() takes keyword arguments for fields; "
                    f"legacy positional alias must be str or None, got {type(pos_arg).__name__}"
                )
            if alias_kw is not None:
                raise TypeError(f"{type(self).__name__}() got multiple values for argument 'alias'")
            alias_arg: str | None = pos_arg
            used_legacy_alias = True
        else:
            alias_arg = alias_kw
            used_legacy_alias = alias_kw is not None

        session = values.pop("session", None)
        values = _normalise_entity_values(self.__class__, values)
        if used_legacy_alias:
            cls_name = type(self).__name__
            shaped = "None" if alias_arg is None else repr(alias_arg)
            suggestion = (
                f"{cls_name}.alias()" if alias_arg is None else f"{cls_name}.alias({alias_arg!r})"
            )
            warnings.warn(
                f"{cls_name}({shaped}) is deprecated for query aliasing and will be removed "
                f"in a future release; use {suggestion} instead.",
                DeprecationWarning,
                stacklevel=2,
            )
            # Legacy alias construction always behaved as a query variable:
            # attribute reads returned ``BoundField`` even when field values
            # were supplied alongside the alias.
            self._is_query_alias = True
        else:
            # Zero-argument construction creates an entity with all declared
            # defaults applied; it is never a query variable.
            self._is_query_alias = False

        cached_label = getattr(self.__class__, "_cached_label", None)
        if not cached_label:
            cached_label = self.__labels__[0] if self.__labels__ else self.__class__.__name__
        self._alias = alias_arg or _get_next_alias(cached_label)
        self._cached_alias = self._alias
        self._bound_fields: dict[str, BoundField[Any]] = {}
        self._session_ref: weakref.ref[Any] | None = (
            weakref.ref(session) if session is not None else None
        )
        hydrated_values: dict[str, Any] = {}
        schema = getattr(self, "_schema_fields", {})
        for k, v in values.items():
            hydrated_values[k] = _hydrate_field_value(schema.get(k), v)
        self._defaulted_fields = _apply_field_defaults(hydrated_values, schema)
        for k, v in hydrated_values.items():
            field_desc = schema.get(k)
            if field_desc is not None:
                field_desc.validate_value(v, self.__class__)
        self._element_id: str | None = None
        self._raw_id: int | str | None = None
        self._loaded_labels: frozenset[str] | None = None
        self._loaded_relationships: dict[str, _LoadedRelationshipEntry] = {}
        self._values: dict[str, Any] = hydrated_values
        self._dirty_fields: dict[str, Any] = dict(hydrated_values)
        if session is not None and getattr(session, "identity_map_enabled", False):
            session.register(self)

    def _set_loaded(
        self,
        attr: str,
        items: Sequence[Node],
        edges: Sequence[tuple[Node, Relationship]] | None = None,
    ) -> None:
        """Populates the relationship cache for ``attr`` (used by eager loading)."""
        cache = getattr(self, "_loaded_relationships", None)
        if not isinstance(cache, dict):
            cache = {}
            object.__setattr__(self, "_loaded_relationships", cache)
        cache[attr] = _LoadedRelationshipEntry(
            items=tuple(items),
            edges=tuple(edges) if edges is not None else None,
        )

    def _attach_session(self, session: Any) -> None:
        """[Experimental] Attaches a session via weak reference for Active Record `.save()` ergonomics."""
        self._session_ref = weakref.ref(session)

    def _validate_for_save(self) -> None:
        """Validates all schema fields on this node before saving or flushing."""
        schema = getattr(self, "_schema_fields", {})
        for name, field_desc in schema.items():
            if name in self._values:
                val = self._values[name]
                field_desc.validate_value(val, self.__class__)

    def save(self, session: Any = None, key_field: str | None = None) -> Any:
        """[Experimental] Persists dirty property changes to the database using Active Record ergonomics.

        Technique: Active Record + Data Mapper Fusion
        --------------------------------------------
        Combines the intuitive convenience of Active Record (`entity.save()`) with the
        clean architecture of Data Mapper (the entity contains zero database dialect or
        connection logic, delegating persistence to the active Session).

        Args:
            session: Explicit Session to persist through. If omitted, uses the session
                attached during initialization or registration.
            key_field: Unique primary key property name. Defaults to the model's
                declared `Field(primary_key=True)`, falling back to 'id'.

        Returns:
            BulkExecutionResult if flushed, or None if no dirty fields were pending.

        Raises:
            RuntimeError: If no session is passed and no session was previously attached.
        """
        self._validate_for_save()
        active_session = session
        if active_session is None and self._session_ref is not None:
            active_session = self._session_ref()

        if active_session is None:
            msg = (
                f"Cannot save {self.__class__.__name__}: No active Session attached. "
                "Pass session explicitly: node.save(session=session) or register with session first."
            )
            raise RuntimeError(msg)

        if session is not None:
            self._attach_session(session)

        if not self._dirty_fields:
            return None
        _check_stale_model_binding(self)

        resolved_key_field = key_field
        if resolved_key_field is None:
            resolved_key_field = _require_write_key_field(
                self.__class__, key_field, layer="Node.save"
            )

        record = {k: serialize_param_value(v) for k, v in self._dirty_fields.items()}
        primary_val = self.get(resolved_key_field)
        primary_attr = _attr_name_for_property(self.__class__, resolved_key_field)
        if (
            primary_val is not None
            and primary_attr not in record
            and resolved_key_field not in record
        ):
            record[resolved_key_field] = serialize_param_value(primary_val)

        plan = active_session.bulk_upsert(
            model=self.__class__,
            data=[record],
            key_field=resolved_key_field,
            defaulted_fields=[{k for k in self._defaulted_fields if k in record}],
        )
        track = getattr(active_session, "_track_transaction_entities", None)
        if callable(track):
            track(self)
        result = active_session.run_bulk(plan)
        self.clear_dirty()
        dirty_nodes = getattr(active_session, "_dirty_nodes", None)
        if isinstance(dirty_nodes, set):
            dirty_nodes.discard(self)
        return result

    async def async_save(self, session: Any = None, key_field: str | None = None) -> Any:
        """[Experimental] Asynchronously persists dirty property changes to the database using Active Record ergonomics.

        Technique: Active Record + Data Mapper Fusion
        --------------------------------------------
        Combines the intuitive convenience of Active Record (`await entity.async_save()`) with
        the clean architecture of Data Mapper (the entity contains zero database dialect or
        connection logic, delegating persistence to the active AsyncSession).

        Args:
            session: Explicit AsyncSession to persist through. If omitted, uses the session
                attached during initialization or registration.
            key_field: Unique primary key property name. Defaults to the model's
                declared `Field(primary_key=True)`, falling back to 'id'.

        Returns:
            BulkExecutionResult if flushed, or None if no dirty fields were pending.

        Raises:
            RuntimeError: If no session is passed and no session was previously attached.
        """
        self._validate_for_save()
        active_session = session
        if active_session is None and self._session_ref is not None:
            active_session = self._session_ref()

        if active_session is None:
            msg = (
                f"Cannot save {self.__class__.__name__}: No active AsyncSession attached. "
                "Pass session explicitly: await node.async_save(session=session) or register first."
            )
            raise RuntimeError(msg)

        if session is not None:
            self._attach_session(session)

        if not self._dirty_fields:
            return None
        _check_stale_model_binding(self)

        resolved_key_field = key_field
        if resolved_key_field is None:
            resolved_key_field = _require_write_key_field(
                self.__class__, key_field, layer="Node.async_save"
            )

        record = {k: serialize_param_value(v) for k, v in self._dirty_fields.items()}
        primary_val = self.get(resolved_key_field)
        primary_attr = _attr_name_for_property(self.__class__, resolved_key_field)
        if (
            primary_val is not None
            and primary_attr not in record
            and resolved_key_field not in record
        ):
            record[resolved_key_field] = serialize_param_value(primary_val)

        plan = active_session.bulk_upsert(
            model=self.__class__,
            data=[record],
            key_field=resolved_key_field,
            defaulted_fields=[{k for k in self._defaulted_fields if k in record}],
        )
        track = getattr(active_session, "_track_transaction_entities", None)
        if callable(track):
            track(self)
        result = await active_session.run_bulk(plan)
        self.clear_dirty()
        dirty_nodes = getattr(active_session, "_dirty_nodes", None)
        if isinstance(dirty_nodes, set):
            dirty_nodes.discard(self)
        return result

    alias = _AliasDescriptor()

    @property
    def element_id(self) -> str | None:
        """Returns the engine-assigned element ID for a hydrated node, if known."""
        return self._element_id

    @property
    def labels(self) -> frozenset[str]:
        """Returns the loaded graph labels for this node, or declared labels if unsaved."""
        if self._loaded_labels is not None:
            return self._loaded_labels
        return frozenset(self.class_labels)

    @property
    def dirty_fields(self) -> dict[str, Any]:
        """Returns a dictionary of modified property names and their updated values."""
        return dict(self._dirty_fields)

    def clear_dirty(self) -> None:
        """Clears recorded dirty fields after a commit or save."""
        self._dirty_fields.clear()

    def get(self, name: str, default: Any = None) -> Any:
        """Retrieves an in-memory property value by attribute or database name."""
        return self._values.get(_attr_name_for_property(type(self), name), default)

    def __setattr__(self, name: str, value: Any) -> None:
        if name.startswith("_"):
            super().__setattr__(name, value)
        else:
            descriptor = inspect.getattr_static(type(self), name, None)
            if isinstance(descriptor, property):
                setter = descriptor.fset
                if setter is None:
                    raise AttributeError(
                        f"property '{name}' of '{type(self).__name__}' object has no setter"
                    )
                setter(self, value)
                return
            if not hasattr(self, "_values"):
                self._values = {}
            if not hasattr(self, "_dirty_fields"):
                self._dirty_fields = {}
            if not hasattr(self, "_defaulted_fields"):
                self._defaulted_fields = set()
            if hasattr(self, "_schema_fields") and name in self._schema_fields:
                field_desc = self._schema_fields[name]
                if field_desc.primary_key and (
                    getattr(self, "_loaded_labels", None) is not None
                    or getattr(self, "_raw_id", None) is not None
                    or getattr(self, "_element_id", None) is not None
                ):
                    current = self._values.get(name)
                    if value != current:
                        raise SchemaValidationError(
                            f"Cannot change primary key '{name}' on loaded {type(self).__name__}",
                            code="SCHEMA_VALIDATION_ERROR",
                            context={
                                "model": type(self).__name__,
                                "field": name,
                                "current": repr(current),
                            },
                        )
                value = _hydrate_field_value(field_desc, value)
                field_desc.validate_value(value, self.__class__)
            self._values[name] = value
            self._dirty_fields[name] = value
            self._defaulted_fields.discard(name)
            session_ref = getattr(self, "_session_ref", None)
            if session_ref is not None:
                active_session = session_ref()
                if active_session is not None:
                    mark_dirty = getattr(active_session, "_mark_dirty", None)
                    if callable(mark_dirty):
                        mark_dirty(self)

    def count(self) -> AggregationExpr:
        """Returns a `COUNT(alias)` node aggregation expression."""
        return AggregationExpr(self._alias, "*", "count")

    def project(
        self,
        *props: str,
        all_properties: bool = False,
        **computed: _MapValue,
    ) -> MapProjectionExpr:
        """Builds a map projection over this node: ``node {.prop, .*, key: expr}``."""
        return MapProjectionExpr(self, props, all_properties, computed)

    if not TYPE_CHECKING:

        def __getattr__(self, name: str) -> BoundField[Any]:
            """Dynamically resolves unknown property names on legacy aliased nodes."""
            if name.startswith("_"):
                raise AttributeError(name)
            if self._schema_fields:
                if name not in self._schema_fields:
                    matches = difflib.get_close_matches(
                        name, self._schema_fields.keys(), n=1, cutoff=0.6
                    )
                    suggestion = f". Did you mean '{matches[0]}'?" if matches else ""
                    raise AttributeError(
                        f"'{type(self).__name__}' has no property '{name}'{suggestion}"
                    )
            if not getattr(self, "_is_query_alias", False):
                raise AttributeError(f"'{type(self).__name__}' object has no attribute '{name}'")
            if name not in self._bound_fields:
                self._bound_fields[name] = BoundField(self._alias, name, model_class=self.__class__)
            return self._bound_fields[name]


@dataclass_transform(kw_only_default=True, field_specifiers=(Field, VectorProperty))
class Relationship:
    """Base class for Voyager OGM Graph Relationship Entities.

    Can be directly subclassed or automatically injected via `@relationship`.

    Attributes:
        __type__: Relationship type string in the database (e.g. 'ACTED_IN').
            A class may set this directly in its body; an explicit ``type_name``
            keyword or decorator argument overrides it.
        __direction__: Edge traversal direction ('outgoing', 'incoming', 'undirected').
        _schema_fields: Dictionary of property field descriptors.

    Example:
        >>> class ActedIn(Relationship, type_name="ACTED_IN"):
        ...     role: str
        ...     since: int = 2000
        >>> class Directed(Relationship):
        ...     __type__ = "DIRECTED"
        ...     since: int = 2000
    """

    __type__: ClassVar[str] = ""
    __description__: ClassVar[str | None] = None
    __direction__: ClassVar[str] = "outgoing"
    __source_labels__: ClassVar[list[str]] = []
    __target_labels__: ClassVar[list[str]] = []
    _cached_type: ClassVar[str] = ""
    _cached_types: ClassVar[list[str]] = []
    _schema_fields: ClassVar[dict[str, Mapped[Any]]] = {}

    def __init_subclass__(
        cls,
        type_name: str | None = None,
        type_: str | None = None,
        direction: str | None = None,
        **kwargs: Any,
    ) -> None:
        """Initializes Relationship subclass metadata.

        Args:
            type_name: Database edge type string. Defaults to uppercase class name.
            type_: Alias for type_name.
            direction: Traversal direction ('outgoing', 'incoming', 'undirected').
                Defaults to a class-body ``__direction__``, then 'outgoing'.
            **kwargs: Endpoint keywords (``source_node``/``target_node`` model
                classes, or ``source_labels``/``target_labels`` and their
                ``from_labels``/``to_labels`` aliases) and the ``type`` alias;
                anything else is passed to super.

        Note:
            Precedence for the effective type is: an explicit ``type_name``/
            ``type_``/``type`` keyword, then a class-body ``__type__``
            declaration, then the uppercase class name. A decorator argument is
            explicit at the use site and therefore overrides class-body
            declarations. Endpoints and direction follow the same rule: keywords
            first, then class-body ``__source_labels__``/``__target_labels__``/
            ``__direction__`` (which ``@relationship`` sets), then no endpoints
            and 'outgoing'.
        """
        own = {
            key: kwargs.pop(key)
            for key in (
                "type",
                "source_labels",
                "from_labels",
                "source_node",
                "target_labels",
                "to_labels",
                "target_node",
            )
            if key in kwargs
        }
        super().__init_subclass__(**kwargs)
        declared_type = _resolve_declared_type(cls)
        resolved_type = (
            type_name or type_ or own.get("type") or declared_type or cls.__name__.upper()
        )
        cls.__type__ = resolved_type
        cls.__direction__ = direction or cls.__dict__.get("__direction__") or "outgoing"
        source_labels = own.get("source_labels") or own.get("from_labels")
        if not source_labels and "source_node" in own:
            src = own["source_node"]
            source_labels = getattr(src, "__labels__", [getattr(src, "__name__", str(src))])
        if not source_labels:
            source_labels = cls.__dict__.get("__source_labels__")
        target_labels = own.get("target_labels") or own.get("to_labels")
        if not target_labels and "target_node" in own:
            tgt = own["target_node"]
            target_labels = getattr(tgt, "__labels__", [getattr(tgt, "__name__", str(tgt))])
        if not target_labels:
            target_labels = cls.__dict__.get("__target_labels__")
        cls.__source_labels__ = list(source_labels) if source_labels else []
        cls.__target_labels__ = list(target_labels) if target_labels else []
        cls._cached_type = cls.__type__
        cls._cached_types = [cls.__type__]
        _process_type_annotations(cls)
        register_model_class(cls)
        _register_model_by_identity(cls)
        cls.register_schema()

    @classmethod
    def register_schema(cls, registry: Any = None) -> None:
        """Registers this Relationship model's schema into the NativeSchemaRegistry.

        The entry is keyed by the model's module-qualified identity, so models
        with the same class name in different modules stay separate.

        Args:
            registry: Optional NativeSchemaRegistry instance. If None, registers
                in the shared global registry (NativeSchemaRegistry.global_registry()).
        """
        if NativeSchemaRegistry is None:
            return
        _invalidate_native_key_cache(cls)
        try:
            reg = registry if registry is not None else NativeSchemaRegistry.global_registry()
            name = cls.__name__
            type_name = getattr(cls, "__type__", None) or name.upper()
            source_labels = list(getattr(cls, "__source_labels__", []))
            target_labels = list(getattr(cls, "__target_labels__", []))
            fields = getattr(cls, "_schema_fields", {})
            direction = getattr(cls, "__direction__", "outgoing")
            directed = direction != "undirected"
            model_id = _model_identity(cls)
            fulltext_indexes = getattr(cls, "__fulltext_indexes__", None)
            ft_list = None
            if fulltext_indexes is not None:
                ft_list = [
                    ft.to_dict() if hasattr(ft, "to_dict") else ft for ft in fulltext_indexes
                ]
            description = cls.__dict__.get("__description__", None)
            reg.register_relationship(
                name,
                type_name,
                source_labels if source_labels else None,
                target_labels if target_labels else None,
                fields,
                directed,
                ft_list,
                model_id=model_id,
                description=description,
            )
        except Exception as e:
            logger.warning(
                "Failed to register schema for relationship model %s: %s",
                cls.__name__,
                e,
            )
            raise

    @classmethod
    def from_graph_relationship(cls, relationship: GraphRelationship) -> Self:
        """Hydrates an instance of this Relationship model from a returned :class:`GraphRelationship`.

        Validates that ``relationship.type`` matches the model's declared relationship type,
        verifies that all required non-nullable fields without defaults are supplied,
        maps database property names (``Field(name=...)``) back to Python attributes,
        and hydrates/validates field values.

        Args:
            relationship: Returned :class:`GraphRelationship` entity.

        Returns:
            A populated instance of ``cls``.

        Raises:
            TypeError: If called directly on :class:`Relationship` or if ``relationship`` is
                not a :class:`GraphRelationship`.
            SchemaValidationError: On relationship type mismatch or missing/null required fields.
        """
        if cls is Relationship:
            raise TypeError(
                "Relationship.from_graph_relationship() must be called on a Relationship model subclass"
            )
        if not isinstance(relationship, GraphRelationship):
            raise TypeError(f"Expected GraphRelationship, got {type(relationship).__name__}")
        expected_type = getattr(cls, "__type__", "") or cls.__name__.upper()
        if relationship.type != expected_type:
            raise SchemaValidationError(
                f"Relationship type mismatch for {cls.__name__}: expected {expected_type!r}, "
                f"got {relationship.type!r}",
                code="SCHEMA_VALIDATION_ERROR",
                context={
                    "model": cls.__name__,
                    "expected_type": expected_type,
                    "actual_type": relationship.type,
                },
            )
        _validate_entity_required_fields(cls, relationship.properties)
        instance = cls(**dict(relationship.properties))
        instance._element_id = relationship.element_id
        instance._raw_id = relationship.id
        instance._start_id = relationship.start_id
        instance._end_id = relationship.end_id
        instance._start_element_id = relationship.start_element_id
        instance._end_element_id = relationship.end_element_id
        instance._is_hydrated = True
        return instance

    @classmethod
    def to_json_schema(cls) -> dict[str, Any]:
        """Returns a JSON Schema (draft 2020-12) document for this relationship's properties.

        The mapping rules are those of ``Node.to_json_schema``; endpoints are
        not part of the document (``export_schema`` reports them).

        Returns:
            A JSON-serialisable JSON Schema document.
        """
        from voyager_ogm.schema_export import model_json_schema

        return model_json_schema(cls)

    @classmethod
    def fulltext_search(
        cls,
        query_string: str,
        *,
        yield_node: str = "node",
        yield_score: str = "score",
        dialect: str = "cypher",
    ) -> Any:
        """Starts a fluent Query full-text search against this relationship model's full-text index.

        Note:
            Model-level search methods default to ``dialect='cypher'``. When executing via an active
            session against Memgraph or FalkorDB, prefer ``session.text_search(RelModel, ...)``, which
            automatically inherits the session's active dialect, or pass ``dialect='memgraph'`` /
            ``dialect='falkordb'`` explicitly.

        Args:
            query_string: Full-text search term or expression (e.g. 'search phrase').
            yield_node: Yielded variable alias for the matched relationship entity (default: 'node').
            yield_score: Yielded variable alias for the relevance score (default: 'score').
            dialect: Query dialect ('cypher', 'memgraph', 'falkordb', etc.). Defaults to 'cypher'.

        Returns:
            Fluent Query instance chained with the search procedure and yield clause.
        """
        from voyager_ogm.query import Query

        return Query.fulltext_search(
            cls,
            query_string,
            yield_node=yield_node,
            yield_score=yield_score,
            dialect=dialect,
        )

    text_search = fulltext_search

    def __init__(self, *args: Any, **values: Any) -> None:
        """Instantiates a Relationship entity with property keyword arguments.

        Passing a positional alias string (``ActedIn("r")``) or ``alias=...`` is
        deprecated; use ``ActedIn.alias("r")`` or ``alias(ActedIn, "r")`` instead.
        """
        alias_kw = values.pop("alias", None)
        if len(args) > 1:
            raise TypeError(
                f"{type(self).__name__}() takes keyword arguments for fields "
                f"(or at most 1 deprecated alias argument), got {len(args)} positional arguments"
            )
        if len(args) == 1:
            pos_arg = args[0]
            if pos_arg is not None and not isinstance(pos_arg, str):
                raise TypeError(
                    f"{type(self).__name__}() takes keyword arguments for fields; "
                    f"legacy positional alias must be str or None, got {type(pos_arg).__name__}"
                )
            if alias_kw is not None:
                raise TypeError(f"{type(self).__name__}() got multiple values for argument 'alias'")
            alias_arg: str | None = pos_arg
            used_legacy_alias = True
        else:
            alias_arg = alias_kw
            used_legacy_alias = alias_kw is not None

        if used_legacy_alias:
            cls_name = type(self).__name__
            shaped = "None" if alias_arg is None else repr(alias_arg)
            suggestion = (
                f"{cls_name}.alias()" if alias_arg is None else f"{cls_name}.alias({alias_arg!r})"
            )
            warnings.warn(
                f"{cls_name}({shaped}) is deprecated for query aliasing and will be removed "
                f"in a future release; use {suggestion} instead.",
                DeprecationWarning,
                stacklevel=2,
            )
            self._is_query_alias = True
        else:
            # Zero-argument construction creates an entity with all declared
            # defaults applied; it is never a query variable.
            self._is_query_alias = False

        cached_type = getattr(self.__class__, "_cached_type", None)
        rel_type = (
            getattr(self, "__edge_type__", None)
            or cached_type
            or self.__type__
            or self.__class__.__name__.upper()
        )
        if alias_arg is None:
            self._alias = _get_next_alias(rel_type)
        else:
            self._alias = alias_arg
        auto_alias = alias_arg is None
        self._cached_alias = self._alias
        self._bound_fields: dict[str, BoundField[Any]] = {}
        self._session_ref: weakref.ref[Any] | None = None
        self._element_id: str | None = None
        self._raw_id: int | str | None = None
        self._start_id: int | str | None = None
        self._end_id: int | str | None = None
        self._start_element_id: str | None = None
        self._end_element_id: str | None = None
        self._is_hydrated: bool = False
        values = _normalise_entity_values(self.__class__, values)
        hydrated_values: dict[str, Any] = {}
        schema = getattr(self, "_schema_fields", {})
        for k, v in values.items():
            hydrated_values[k] = _hydrate_field_value(schema.get(k), v)
        self._defaulted_fields = _apply_field_defaults(hydrated_values, schema)
        for k, v in hydrated_values.items():
            field_desc = schema.get(k)
            if field_desc is not None:
                field_desc.validate_value(v, self.__class__)
        self._values = hydrated_values
        self._dirty_fields: dict[str, Any] = dict(hydrated_values)
        if auto_alias:
            _auto_aliased_relationships.add(self)

    def _validate_for_save(self) -> None:
        """Validates all schema fields on this relationship before saving or flushing."""
        schema = getattr(self, "_schema_fields", {})
        for name, field_desc in schema.items():
            if name in self._values:
                val = self._values[name]
                field_desc.validate_value(val, self.__class__)

    alias = _AliasDescriptor()

    @property
    def _alias_is_explicit(self) -> bool:
        """Returns True when the caller supplied the alias instead of auto-generation."""
        return self not in _auto_aliased_relationships

    @property
    def edge_type(self) -> str:
        """Returns the relationship type name (e.g. 'FOLLOWS', 'ACTED_IN')."""
        return (
            getattr(self, "__edge_type__", None) or self.__type__ or self.__class__.__name__.upper()
        )

    def project(
        self,
        *props: str,
        all_properties: bool = False,
        **computed: _MapValue,
    ) -> MapProjectionExpr:
        """Builds a map projection over this relationship."""
        return MapProjectionExpr(self, props, all_properties, computed)

    def _attach_session(self, session: Any) -> None:
        """Attaches a session via weak reference for identity tracking."""
        self._session_ref = weakref.ref(session)

    @property
    def element_id(self) -> str | None:
        """Returns the engine-assigned element ID for a hydrated relationship, if known."""
        return self._element_id

    @property
    def start_id(self) -> int | str | None:
        """Returns the start node raw identifier for a hydrated relationship, if known."""
        return self._start_id

    @property
    def end_id(self) -> int | str | None:
        """Returns the end node raw identifier for a hydrated relationship, if known."""
        return self._end_id

    @property
    def start_element_id(self) -> str | None:
        """Returns the start node element ID for a hydrated relationship, if known."""
        return self._start_element_id

    @property
    def end_element_id(self) -> str | None:
        """Returns the end node element ID for a hydrated relationship, if known."""
        return self._end_element_id

    @property
    def dirty_fields(self) -> dict[str, Any]:
        """Returns a dictionary of modified relationship properties."""
        return dict(self._dirty_fields)

    def clear_dirty(self) -> None:
        """Clears recorded dirty fields after a commit or flush."""
        self._dirty_fields.clear()

    def _canonical_element_id(self) -> str | None:
        return _canonical_element_id(self._element_id, self._raw_id)

    def _identity_token(self) -> tuple[object, ...]:
        if self._element_id is not None:
            return ("eid", type(self), self._element_id)
        pk_field = get_primary_key_field(type(self))
        if pk_field is not None:
            pk_val = self.get(pk_field)
            if pk_val is not None:
                return ("pk", type(self), self.edge_type, pk_val)
        if self._raw_id is not None:
            return ("raw", type(self), str(self._raw_id))
        return ("obj", id(self))

    def __eq__(self, other: object) -> bool:
        if type(other) is not type(self):
            return NotImplemented
        assert isinstance(other, Relationship)
        return self._identity_token() == other._identity_token()

    def __hash__(self) -> int:
        return hash(self._identity_token())

    def get(self, name: str, default: Any = None) -> Any:
        """Retrieves an in-memory property value by attribute or database name."""
        return self._values.get(_attr_name_for_property(type(self), name), default)

    def __setattr__(self, name: str, value: Any) -> None:
        if name.startswith("_"):
            super().__setattr__(name, value)
        else:
            descriptor = inspect.getattr_static(type(self), name, None)
            if isinstance(descriptor, property):
                setter = descriptor.fset
                if setter is None:
                    raise AttributeError(
                        f"property '{name}' of '{type(self).__name__}' object has no setter"
                    )
                setter(self, value)
                return
            if not hasattr(self, "_values"):
                self._values = {}
            if not hasattr(self, "_dirty_fields"):
                self._dirty_fields = {}
            if not hasattr(self, "_defaulted_fields"):
                self._defaulted_fields = set()
            if getattr(self, "_is_hydrated", False):
                has_eid = self._canonical_element_id() is not None
                pk_field = get_primary_key_field(type(self))
                has_pk = pk_field is not None and self.get(pk_field) is not None
                if not has_eid and not has_pk:
                    session_ref = getattr(self, "_session_ref", None)
                    active = session_ref() if session_ref is not None else None
                    dialect = getattr(active, "dialect", None) or "unknown"
                    raise VoyagerError(
                        f"Cannot mutate hydrated {type(self).__name__} on dialect '{dialect}': "
                        "the relationship has neither a native element ID nor a declared "
                        "Field(primary_key=True). Use a graph backend with element IDs or "
                        "declare Field(primary_key=True) on the relationship model.",
                        code="NO_ELEMENT_IDENTITY",
                        context={"model": type(self).__name__, "dialect": str(dialect)},
                    )
            if hasattr(self, "_schema_fields") and name in self._schema_fields:
                field_desc = self._schema_fields[name]
                if field_desc.primary_key and (
                    getattr(self, "_is_hydrated", False)
                    or getattr(self, "_raw_id", None) is not None
                    or getattr(self, "_element_id", None) is not None
                ):
                    current = self._values.get(name)
                    if value != current:
                        raise SchemaValidationError(
                            f"Cannot change primary key '{name}' on loaded {type(self).__name__}",
                            code="SCHEMA_VALIDATION_ERROR",
                            context={
                                "model": type(self).__name__,
                                "field": name,
                                "current": repr(current),
                            },
                        )
                value = _hydrate_field_value(field_desc, value)
                field_desc.validate_value(value, self.__class__)
            self._values[name] = value
            self._dirty_fields[name] = value
            self._defaulted_fields.discard(name)
            session_ref = getattr(self, "_session_ref", None)
            if session_ref is not None:
                active_session = session_ref()
                if active_session is not None:
                    mark_dirty = getattr(active_session, "_mark_dirty", None)
                    if callable(mark_dirty):
                        mark_dirty(self)

    if not TYPE_CHECKING:

        def __getattr__(self, name: str) -> BoundField[Any]:
            """Dynamically resolves unknown edge property names on legacy aliased edges."""
            if name.startswith("_"):
                raise AttributeError(name)
            if self._schema_fields:
                if name not in self._schema_fields:
                    matches = difflib.get_close_matches(
                        name, self._schema_fields.keys(), n=1, cutoff=0.6
                    )
                    suggestion = f". Did you mean '{matches[0]}'?" if matches else ""
                    raise AttributeError(
                        f"'{type(self).__name__}' has no property '{name}'{suggestion}"
                    )
            if not getattr(self, "_is_query_alias", False):
                raise AttributeError(f"'{type(self).__name__}' object has no attribute '{name}'")
            if name not in self._bound_fields:
                self._bound_fields[name] = BoundField(self._alias, name, model_class=self.__class__)
            return self._bound_fields[name]


class _ModelClassMeta(type):
    def __getattr__(cls, name: str) -> BoundField[Any]:
        raise AttributeError(name)


class _NodeModelProtocol(Node, metaclass=_ModelClassMeta):
    """Static view of a plain class decorated with ``@node``."""

    def __init__(self, **values: Any) -> None: ...


class _RelationshipModelProtocol(Relationship, metaclass=_ModelClassMeta):
    """Static view of a plain class decorated with ``@relationship``."""

    def __init__(self, **values: Any) -> None: ...


_FactoryResult = Callable[[type[Any]], type[_NodeModelProtocol]]
_RelationshipFactoryResult = Callable[[type[Any]], type[_RelationshipModelProtocol]]


@overload
def node(target: type[Any], /) -> type[_NodeModelProtocol]: ...


@overload
def node(
    target: str | list[str] | None = None,
    *,
    label: str | list[str] | None = None,
    labels: list[str] | None = None,
) -> _FactoryResult: ...


@dataclass_transform(kw_only_default=True, field_specifiers=(Field, VectorProperty))
def node(target: type | str | list[str] | None = None, **kwargs: Any) -> Any:
    """Decorator to mark a Python class as a Voyager Graph Node.

    Automatically injects `Node` inheritance, extracts Python type annotations,
    and sets up schema reflection.

    Args:
        target: Target class when used as `@node`, or primary label/labels when used as `@node("Person")` or `@node(["User", "Admin"])`.
        **kwargs: Optional configuration parameters, supporting `label="Person"` or `labels=["User", "Admin"]`.

    Returns:
        The decorated Node class with schema descriptors and auto-aliasing.

    Note:
        An explicit decorator label (``@node("Person")``, ``label=...`` or
        ``labels=...``) wins over a class-body ``__label__`` or ``__labels__``
        declaration because it is explicit at the use site. Without an explicit
        decorator label, a class-body ``__label__ = "X"`` is honoured as the
        single-label form of ``__labels__ = ["X"]``.

    Example:
        >>> @node
        ... class User:
        ...     name: str
        ...     age: int
        >>> @node(labels=["User", "Admin"])
        ... class Administrator:
        ...     role: str
        >>> @node
        ... class Film:
        ...     __label__ = "Movie"
        ...     title: str
    """
    raw_label = kwargs.get(
        "label",
        kwargs.get("labels", target if isinstance(target, (str, list)) else None),
    )
    explicit_labels = (
        [raw_label]
        if isinstance(raw_label, str)
        else (list(raw_label) if isinstance(raw_label, list) else None)
    )

    def decorator(cls: type) -> type:
        declared_labels = _resolve_declared_labels(cls)
        cls_labels = explicit_labels or declared_labels or [cls.__name__]

        fields_map = _process_type_annotations(cls)

        if not issubclass(cls, Node):
            ns = dict(cls.__dict__)
            if explicit_labels:
                # The decorator label wins over the class-body alias.
                ns.pop("__label__", None)
            ns["__labels__"] = cls_labels
            ns["_cached_labels"] = list(cls_labels)
            ns["_cached_label"] = cls_labels[0] if cls_labels else cls.__name__
            ns["_schema_fields"] = fields_map
            derived = type(cls.__name__, (cls, Node), ns)
            for f in fields_map.values():
                f._owner = derived
            cast(Any, derived).register_schema()
            return derived
        else:
            if explicit_labels and "__label__" in cls.__dict__:
                # The decorator label wins over the class-body alias.
                delattr(cls, "__label__")
            cls.__labels__ = cls_labels  # type: ignore[attr-defined]
            cls._cached_labels = list(cls_labels)  # type: ignore[attr-defined]
            cls._cached_label = cls_labels[0] if cls_labels else cls.__name__  # type: ignore[attr-defined]
            cls._schema_fields = fields_map  # type: ignore[attr-defined]
            _register_model_by_identity(cls)
            cast(Any, cls).register_schema()
            return cls

    if isinstance(target, type):
        return decorator(target)
    return decorator


@overload
def relationship(target: type[Any], /) -> type[_RelationshipModelProtocol]: ...


@overload
def relationship(
    target: str | None = None,
    *,
    type_name: str | None = None,
    type_: str | None = None,
    type: str | None = None,
    direction: str = "outgoing",
    source_node: type[Any] | None = None,
    target_node: type[Any] | None = None,
    source_labels: list[str] | None = None,
    target_labels: list[str] | None = None,
    from_labels: list[str] | None = None,
    to_labels: list[str] | None = None,
) -> _RelationshipFactoryResult: ...


@dataclass_transform(kw_only_default=True, field_specifiers=(Field, VectorProperty))
def relationship(target: type | str | None = None, **kwargs: Any) -> Any:
    """Decorator to mark a Python class as a Voyager Graph Relationship.

    Automatically injects `Relationship` inheritance, extracts type hints,
    and configures edge direction and type reflection.

    Args:
        target: Target class when used as `@relationship` or type_name string.
        **kwargs: Optional configuration parameters (e.g. `type_name="WORKS_AT"`).

    Returns:
        The decorated Relationship class with schema descriptors.

    Note:
        An explicit decorator type (``@relationship("FOLLOWS")``,
        ``type_name=...``, ``type_=...`` or ``type=...``) wins over a class-body
        ``__type__`` declaration because it is explicit at the use site.

    Example:
        >>> @relationship(type_name="FOLLOWS")
        ... class Follows:
        ...     since: int = 2024
        >>> @relationship
        ... class Directed:
        ...     __type__ = "DIRECTED"
        ...     since: int = 2024
    """
    direction = kwargs.get("direction", "outgoing")
    explicit_type = (
        kwargs.get("type_name")
        or kwargs.get("type_")
        or kwargs.get("type")
        or (target if isinstance(target, str) else None)
    )

    def decorator(cls: type) -> type:
        declared_type = _resolve_declared_type(cls)
        rel_type = explicit_type or declared_type or cls.__name__.upper()

        fields_map = _process_type_annotations(cls)
        source_labels = kwargs.get("source_labels") or kwargs.get("from_labels")
        if not source_labels and "source_node" in kwargs:
            src = kwargs["source_node"]
            source_labels = getattr(src, "__labels__", [getattr(src, "__name__", str(src))])
        target_labels = kwargs.get("target_labels") or kwargs.get("to_labels")
        if not target_labels and "target_node" in kwargs:
            tgt = kwargs["target_node"]
            target_labels = getattr(tgt, "__labels__", [getattr(tgt, "__name__", str(tgt))])
        src_list = list(source_labels) if source_labels else []
        tgt_list = list(target_labels) if target_labels else []

        if not issubclass(cls, Relationship):
            ns = dict(cls.__dict__)
            ns["__type__"] = rel_type
            ns["__direction__"] = direction
            ns["__source_labels__"] = src_list
            ns["__target_labels__"] = tgt_list
            ns["_cached_type"] = rel_type
            ns["_cached_types"] = [rel_type]
            ns["_schema_fields"] = fields_map
            derived = type(cls.__name__, (cls, Relationship), ns)
            for f in fields_map.values():
                f._owner = derived
            cast(Any, derived).register_schema()
            return derived
        else:
            cls.__type__ = rel_type  # type: ignore[attr-defined]
            cls.__direction__ = direction  # type: ignore[attr-defined]
            cls.__source_labels__ = src_list  # type: ignore[attr-defined]
            cls.__target_labels__ = tgt_list  # type: ignore[attr-defined]
            cls._cached_type = rel_type  # type: ignore[attr-defined]
            cls._cached_types = [rel_type]  # type: ignore[attr-defined]
            cls._schema_fields = fields_map  # type: ignore[attr-defined]
            _register_model_by_identity(cls)
            cast(Any, cls).register_schema()
            return cls

    if isinstance(target, type):
        return decorator(target)
    return decorator
