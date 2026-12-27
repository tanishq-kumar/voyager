"""Declarative relationship navigation attributes for Voyager OGM nodes.

``RelationshipTo`` and ``RelationshipFrom`` are descriptors that record mapping
metadata only (relationship type, direction, target model and optional
relationship model). Accessing one on an instance returns a manager; the
manager performs explicit database reads through the session and stages
``connect`` / ``disconnect`` operations in the session's unit of work.

Attribute access itself never queries the database, and no loading mode is
attached to the descriptor. Eager loading belongs to a query.
"""

from __future__ import annotations

import json
import threading
import typing
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Generic, Literal, Self, TypeVar, cast, overload

from voyager_ogm._voyager_rs import VoyagerError
from voyager_ogm.loading import LoadOption, selectinload
from voyager_ogm.types import serialize_param_value

if typing.TYPE_CHECKING:
    from voyager_ogm.models import Node, Relationship
    from voyager_ogm.query import Query
    from voyager_ogm.session import AsyncSession, Session, _SessionBase

__all__ = [
    "AsyncRelationshipManager",
    "LoadOption",
    "RelationshipDescriptor",
    "RelationshipFrom",
    "RelationshipManager",
    "RelationshipTo",
    "selectinload",
]

_T = TypeVar("_T")
_Direction = Literal["outgoing", "incoming", "undirected"]
_Cardinality = Literal["many", "one"]


@dataclass(frozen=True)
class _LoadedRelationshipEntry:
    """Cached eager-loaded target nodes and optional ``(target, edge)`` pairs."""

    items: tuple[Node, ...]
    edges: tuple[tuple[Node, Relationship], ...] | None = None


_MODEL_REGISTRY: dict[str, type[Any]] = {}
_MODEL_REGISTRY_LOCK = threading.RLock()


def _model_registry_key(model: type[Any]) -> str:
    """Returns the module-qualified registry key for a model class."""
    return f"{model.__module__}.{model.__name__}"


def register_model_class(model: type[Any]) -> None:
    """Registers a model class by its module-qualified name.

    Bare class names stay usable as forward references while exactly one
    registered model has that name. The registry is keyed by
    ``module.ClassName`` so same-named classes in different modules stay
    distinct and can be referenced with a qualified string.
    """
    with _MODEL_REGISTRY_LOCK:
        _MODEL_REGISTRY[_model_registry_key(model)] = model


def _clear_model_registry() -> None:
    """Clears the forward-reference registry.

    Intended for test isolation; production code registers models at class
    creation time.
    """
    with _MODEL_REGISTRY_LOCK:
        _MODEL_REGISTRY.clear()


def _resolve_model_reference(reference: Any, *, role: str, attribute: str) -> type[Any]:
    """Resolves a class or string model reference to a registered model class.

    A string with a dot is treated as a module-qualified name and must match
    exactly. A bare string resolves only when exactly one registered model has
    that class name; when several do, the error lists every candidate.
    """
    if isinstance(reference, type):
        return reference
    if isinstance(reference, str):
        with _MODEL_REGISTRY_LOCK:
            if "." in reference:
                resolved = _MODEL_REGISTRY.get(reference)
                known = sorted(_MODEL_REGISTRY)
                if resolved is not None:
                    return resolved
                candidates: list[str] = []
            else:
                candidates = sorted(
                    key for key in _MODEL_REGISTRY if key.rsplit(".", 1)[-1] == reference
                )
                if len(candidates) == 1:
                    return _MODEL_REGISTRY[candidates[0]]
                known = sorted(_MODEL_REGISTRY)
        if len(candidates) > 1:
            raise LookupError(
                f"Relationship attribute '{attribute}' {role} '{reference}' is "
                f"ambiguous: {', '.join(candidates)}. Use a module-qualified name."
            )
        hint = f" Known models: {', '.join(known)}." if known else ""
        raise LookupError(
            f"Relationship attribute '{attribute}' {role} '{reference}' is not a "
            f"registered Node or Relationship model.{hint}"
        )
    raise TypeError(
        f"Relationship attribute '{attribute}' {role} must be a model class or a "
        f"model name string, got {type(reference).__name__}"
    )


def _property_attr(model: type[Any], prop_name: str) -> str:
    """Returns the Python attribute name for a database property name."""
    for attr, field in getattr(model, "_schema_fields", {}).items():
        if (getattr(field, "name", None) or attr) == prop_name:
            return attr
    return prop_name


def _instance_value(instance: Any, prop_name: str) -> Any:
    """Reads a property by database property name from an entity instance."""
    attr = _property_attr(type(instance), prop_name)
    getter = getattr(instance, "get", None)
    if callable(getter):
        return getter(attr)
    return getattr(instance, attr, None)


def _model_labels(model: type[Any]) -> list[str]:
    """Returns the labels used in a MATCH pattern for a node model."""
    labels = getattr(model, "__labels__", None)
    if labels:
        return list(labels)
    cached = getattr(model, "_cached_labels", None)
    if cached:
        return list(cached)
    return [model.__name__]


def _is_age_dialect(dialect: str) -> bool:
    """Returns whether the session dialect speaks Apache AGE agtype values."""
    return str(dialect or "").lower() in ("age", "apache_age", "postgres_age")


def _decode_age_scalar(value: Any) -> Any:
    """Decodes one projected Apache AGE agtype scalar.

    AGE returns every projected property as agtype text, so a string property
    arrives as a JSON-quoted string (``'"Bob"'``) and an integer arrives as its
    JSON text (``'18'`` or ``18`` depending on the backend). Decoding the JSON
    text restores the declared Python types. Values that are already native or
    are not JSON text pass through unchanged.

    Args:
        value: A projected scalar from an AGE result row.

    Returns:
        The decoded scalar.
    """
    if not isinstance(value, str):
        return value
    try:
        return json.loads(value)
    except (json.JSONDecodeError, ValueError):
        return value


def _projection_columns(model: type[Any]) -> tuple[tuple[str, str], ...]:
    """Returns ``(attribute, database_property)`` pairs for a model's fields.

    Only declared scalar fields are included. Relationship descriptors are not
    properties, so they are never projected.
    """
    columns: list[tuple[str, str]] = []
    for attr, field in getattr(model, "_schema_fields", {}).items():
        prop_name = str(getattr(field, "name", None) or attr)
        columns.append((str(attr), prop_name))
    return tuple(columns)


def _bind_predicate(expr: Any, target_model: type[Any], target_alias: str, query: Any) -> Any:
    """Binds class-level target predicates to the navigation target alias.

    Class-level field resolution in :class:`Query` finds patterns by label, so a
    self-referential relationship (for example ``Person.friends``) would see both
    the source and the target pattern as candidates. The manager knows the exact
    target alias, so it binds target-model expressions directly instead.
    """
    from voyager_ogm.expressions import (
        AliasedExpr,
        BinaryExpr,
        FunctionExpr,
        PropExpr,
        UnaryExpr,
    )
    from voyager_ogm.models import AggregationExpr, BoundField, Mapped, PredicateExpr

    if isinstance(expr, Mapped):
        owner = getattr(expr, "_owner", None)
        if owner is target_model:
            return BoundField(target_alias, expr.name or "", model_class=owner)
        return query._resolve_expr(expr)

    if isinstance(expr, BoundField):
        if not expr.target_alias and expr.model_class is target_model:
            return BoundField(target_alias, expr.field_name, model_class=expr.model_class)
        if not expr.target_alias:
            return query._resolve_expr(expr)
        return expr

    if isinstance(expr, PropExpr):
        if not expr.target_alias and expr.model_class is target_model:
            return PropExpr(target_alias, expr.field_name, model_class=expr.model_class)
        if not expr.target_alias:
            return query._resolve_expr(expr)
        return expr

    if isinstance(expr, PredicateExpr):
        target = expr.target
        if not target and expr.model_class is target_model:
            target = target_alias
        elif not target:
            resolved = query._resolve_expr(expr)
            return resolved
        return PredicateExpr(
            target,
            expr.field,
            expr.op,
            _bind_predicate(expr.value, target_model, target_alias, query),
            model_class=expr.model_class,
        )

    if isinstance(expr, AggregationExpr):
        if expr.expr is not None:
            return AggregationExpr(
                _bind_predicate(expr.expr, target_model, target_alias, query),
                func=expr.func,
                model_class=expr.model_class,
            )
        target = expr.target
        if not target and expr.model_class is target_model:
            target = target_alias
        elif not target:
            return query._resolve_expr(expr)
        return AggregationExpr(
            target,
            expr.field,
            expr.func,
            model_class=expr.model_class,
        )

    if isinstance(expr, BinaryExpr):
        return BinaryExpr(
            _bind_predicate(expr.left, target_model, target_alias, query),
            expr.op,
            _bind_predicate(expr.right, target_model, target_alias, query),
        )

    if isinstance(expr, UnaryExpr):
        return UnaryExpr(
            expr.op,
            _bind_predicate(expr.operand, target_model, target_alias, query),
        )

    if isinstance(expr, FunctionExpr):
        return FunctionExpr(
            expr.name,
            [_bind_predicate(arg, target_model, target_alias, query) for arg in expr.args],
        )

    if isinstance(expr, AliasedExpr):
        return AliasedExpr(
            _bind_predicate(expr.expr, target_model, target_alias, query),
            expr.alias,
        )

    if isinstance(expr, (list, tuple)):
        return type(expr)(
            [_bind_predicate(item, target_model, target_alias, query) for item in expr]
        )

    return expr


@dataclass
class _PendingRelationship:
    """One staged connect or disconnect operation in the unit of work."""

    action: Literal["connect", "disconnect"]
    source: Any
    descriptor: RelationshipDescriptor
    target_model: type[Any]
    target: Any
    properties: dict[str, Any] | None


class RelationshipDescriptor(Generic[_T]):
    """Declarative relationship navigation attribute on a Node model.

    The descriptor stores mapping metadata and resolves string forward
    references lazily, so circular references between models are supported.
    Class access returns the descriptor itself; instance access returns a
    manager and performs no I/O.

    Attributes:
        target: Target node model class or model name string.
        rel_type: Graph relationship type (e.g. ``"KNOWS"``).
        model: Optional relationship model class or model name string.
        direction: Traversal direction from the declaring node.
    """

    direction: _Direction = "outgoing"

    def __init__(
        self,
        target: type[Any] | str | None = None,
        rel_type: str | None = None,
        model: type[Any] | str | None = None,
        *,
        relationship_model: type[Any] | str | None = None,
        direction: _Direction | None = None,
        cardinality: _Cardinality = "many",
    ) -> None:
        """Initializes a relationship navigation descriptor.

        Args:
            target: Target node model class or model name string.
            rel_type: Graph relationship type.
            model: Optional relationship model carrying edge properties.
            relationship_model: Alias for ``model``.
            direction: Optional direction override (defaults to the descriptor
                subclass direction).
            cardinality: Relationship cardinality metadata (``"many"`` or
                ``"one"``). Defaults to ``"many"``.
        """
        if target is None:
            raise TypeError(f"{type(self).__name__} requires a 'target' model class or model name")
        if not rel_type or not isinstance(rel_type, str):
            raise TypeError(f"{type(self).__name__} requires a non-empty 'rel_type' string")
        if relationship_model is not None and model is not None and relationship_model is not model:
            raise TypeError("Pass only one of 'model' or 'relationship_model'")
        self.target = target
        self.rel_type = rel_type
        self.model = relationship_model if relationship_model is not None else model
        if direction is not None and direction not in (
            "outgoing",
            "incoming",
            "undirected",
        ):
            raise ValueError(
                f"direction must be 'outgoing', 'incoming' or 'undirected', got {direction!r}"
            )
        if direction is not None:
            self.direction = direction
        if cardinality not in ("many", "one"):
            raise ValueError(f"cardinality must be 'many' or 'one', got {cardinality!r}")
        self.cardinality: _Cardinality = cardinality
        self._attr_name: str | None = None
        self._owner: type[Any] | None = None
        self._resolved_target: type[Any] | None = None
        self._resolved_model: type[Any] | None = None
        self._resolved = False

    def __class_getitem__(cls, item: Any) -> type[RelationshipDescriptor[Any]]:
        """Accepts ``RelationshipTo["Person"]`` in type annotations.

        The target comes from the descriptor instance, so the subscription is
        purely a typing convenience and returns the descriptor class.
        """
        del item
        return cls

    def __set_name__(self, owner: type[Any], name: str) -> None:
        """Records the owning model and attribute name."""
        self._owner = owner
        self._attr_name = name
        register_model_class(owner)

    def _set_owner(self, owner: type[Any], name: str) -> None:
        """Binds the descriptor to a class when discovered through annotations."""
        self._owner = owner
        if self._attr_name is None:
            self._attr_name = name

    @overload
    def __get__(self, instance: None, owner: type[object] | None = None) -> Self: ...

    @overload
    def __get__(
        self, instance: object, owner: type[object] | None = None
    ) -> RelationshipManager[_T] | AsyncRelationshipManager[_T]: ...

    def __get__(
        self, instance: object | None, owner: type[object] | None = None
    ) -> Self | RelationshipManager[_T] | AsyncRelationshipManager[_T]:
        """Returns the descriptor on class access or a manager on instance access."""
        if instance is None:
            return self
        self.resolve()
        from voyager_ogm.session import AsyncSession

        ref = getattr(instance, "_session_ref", None)
        session = ref() if ref is not None else None
        if isinstance(session, AsyncSession):
            return AsyncRelationshipManager(instance, self)
        return RelationshipManager(instance, self)

    def resolve(self) -> type[Any]:
        """Resolves and returns the target node model, or raises a clear error."""
        if not self._resolved:
            self._resolved_target = _resolve_model_reference(
                self.target,
                role="target",
                attribute=self._attr_name or "",
            )
            if self.model is not None:
                self._resolved_model = _resolve_model_reference(
                    self.model,
                    role="relationship model",
                    attribute=self._attr_name or "",
                )
            self._resolved = True
        assert self._resolved_target is not None
        return self._resolved_target

    @property
    def resolved_model(self) -> type[Any] | None:
        """Returns the optional resolved relationship model class."""
        self.resolve()
        return self._resolved_model

    def to_declaration(self) -> dict[str, Any]:
        """Returns the native registry declaration for this attribute.

        String references are stored unresolved so the registry can round-trip
        before every target model has been defined.
        """
        target = self.target
        target_model = target.__name__ if isinstance(target, type) else str(target)
        model = self.model
        relationship_model = (
            model.__name__ if isinstance(model, type) else (str(model) if model else None)
        )
        declaration: dict[str, Any] = {
            "name": self._attr_name or "",
            "rel_type": self.rel_type,
            "direction": self.direction,
            "target_model": target_model,
            "relationship_model": relationship_model,
        }
        if self.cardinality != "many":
            declaration["cardinality"] = self.cardinality
        return declaration

    def __repr__(self) -> str:
        owner = self._owner.__name__ if self._owner is not None else ""
        attr = self._attr_name or ""
        prefix = f"{owner}.{attr}" if owner and attr else type(self).__name__
        return (
            f"{type(self).__name__}({prefix!r}, target={self.target!r}, rel_type={self.rel_type!r})"
        )


class RelationshipTo(RelationshipDescriptor[_T]):
    """Outgoing relationship navigation attribute: ``(source)-[:TYPE]->(target)``."""

    direction: _Direction = "outgoing"


class RelationshipFrom(RelationshipDescriptor[_T]):
    """Incoming relationship navigation attribute: ``(source)<-[:TYPE]-(target)``."""

    direction: _Direction = "incoming"


def collect_relationship_descriptors(
    cls: type[Any],
) -> dict[str, RelationshipDescriptor[Any]]:
    """Collects inherited and directly declared relationship descriptors.

    Args:
        cls: Node model class being created.

    Returns:
        Descriptors keyed by attribute name, inherited declarations first.
    """
    descriptors: dict[str, RelationshipDescriptor[Any]] = {}
    for base in reversed(cls.__mro__):
        inherited = base.__dict__.get("_schema_relationships")
        if isinstance(inherited, dict):
            descriptors.update(inherited)
    for name, value in cls.__dict__.items():
        if isinstance(value, RelationshipDescriptor):
            value._set_owner(cls, name)
            descriptors[name] = value
    cls._schema_relationships = descriptors
    return descriptors


def _relationship_write_dialect(session: Any) -> str:
    """Returns the normalized dialect that will compile relationship writes."""
    return str(getattr(session, "dialect", "") or "cypher").lower()


def _require_relationship_write_support(session: Any, attribute: str) -> None:
    """Rejects staged edge writes on read-only query dialects before any I/O.

    SQL/PGQ (``sql_pgq`` and ``duck_pgq``) compiles to the read-only
    ``GRAPH_TABLE`` operator, which has no edge mutation form.

    Args:
        session: Session that will execute the staged operation.
        attribute: Relationship attribute name used in the error message.

    Raises:
        VoyagerError: With code ``UNSUPPORTED_FEATURE`` when the dialect cannot
            express a relationship write.
    """
    dialect = _relationship_write_dialect(session)
    if dialect in ("sql_pgq", "duck_pgq", "duckpgq"):
        raise VoyagerError(
            f"Relationship '{attribute}' cannot connect or disconnect on dialect "
            f"'{dialect}': SQL/PGQ GRAPH_TABLE is a read-only query operator and "
            "cannot express relationship writes.",
            code="UNSUPPORTED_FEATURE",
        )


@dataclass(frozen=True)
class _NavigationProjection:
    """Projected target columns for one navigation query.

    Attributes:
        target_alias: Query alias of the navigated target node, used in errors.
        columns: ``(attribute, database_property)`` pairs in projection order.
            The attribute name doubles as the stable result-column alias.
    """

    target_alias: str
    columns: tuple[tuple[str, str], ...]


@dataclass(frozen=True)
class _EdgeProjection:
    """Projected relationship model columns and optional element ID alias."""

    rel_model: type[Relationship]
    columns: tuple[tuple[str, str, str], ...]
    eid_alias: str | None


_EXPLICIT_SQL_NULL_DIALECTS = frozenset(
    {
        "sql_pgq",
        "pgq",
        "sql",
        "postgres",
        "postgresql",
        "postgres_pgq",
        "postgres19",
        "postgresql19",
        "duckdb",
        "duckpgq",
        "duck_pgq",
    }
)


class _RelationshipManagerBase(Generic[_T]):
    """Shared binding, query building, hydration and staging for managers."""

    def __init__(self, instance: Any, descriptor: RelationshipDescriptor[_T]) -> None:
        """Binds a manager to an instance and its descriptor."""
        self._instance = instance
        self._descriptor = descriptor

    @property
    def _session(self) -> Session:
        """Returns the instance's session or raises a clear error."""
        ref = getattr(self._instance, "_session_ref", None)
        session = ref() if ref is not None else None
        if session is None:
            raise RuntimeError(
                f"Cannot use relationship '{self._descriptor._attr_name}' on a "
                f"{type(self._instance).__name__} instance with no session. "
                "Create it with session=..., register it with a session, or load it "
                "through a session query."
            )
        return cast("Session", session)

    @property
    def descriptor(self) -> RelationshipDescriptor[_T]:
        """The owning descriptor."""
        return self._descriptor

    @property
    def is_loaded(self) -> bool:
        """Returns whether an eager-loaded cache entry exists for this attribute (0 I/O)."""
        return self._get_loaded_entry() is not None

    def _get_loaded_entry(self) -> _LoadedRelationshipEntry | None:
        attr = self._descriptor._attr_name
        if not attr:
            return None
        cache = getattr(self._instance, "_loaded_relationships", None)
        if isinstance(cache, dict):
            entry = cache.get(attr)
            if isinstance(entry, _LoadedRelationshipEntry):
                return entry
        return None

    def _set_loaded_entry(
        self,
        items: Sequence[_T],
        edges: Sequence[tuple[_T, Relationship]] | None = None,
    ) -> None:
        attr = self._descriptor._attr_name
        if not attr:
            return
        setter = getattr(self._instance, "_set_loaded", None)
        if callable(setter):
            setter(attr, items, edges=edges)

    def _one_result(self, items: Sequence[_T]) -> _T | None:
        if len(items) > 1:
            attribute = self._descriptor._attr_name or ""
            raise VoyagerError(
                f"Expected at most one target for relationship '{attribute}', found {len(items)}.",
                code="SCHEMA_ERROR",
                context={"attribute": attribute, "count": len(items)},
            )
        return items[0] if items else None

    def _require_edge_model(self) -> type[Relationship]:
        rel_model = self._descriptor.resolved_model
        if rel_model is None:
            attribute = self._descriptor._attr_name or ""
            raise VoyagerError(
                f"Cannot call with_edges() on relationship '{attribute}': "
                f"no relationship model was passed to {type(self._descriptor).__name__}.",
                code="SCHEMA_ERROR",
                context={"attribute": attribute},
            )
        return cast("type[Relationship]", rel_model)

    def _source_key(self) -> tuple[str, Any]:
        """Returns the source primary key property name and value."""
        from voyager_ogm.models import get_primary_key_field

        source_model = type(self._instance)
        key_field = get_primary_key_field(source_model)
        if key_field is None:
            raise RuntimeError(
                f"Cannot navigate relationship '{self._descriptor._attr_name}': "
                f"{source_model.__name__} declares no primary key."
            )
        value = _instance_value(self._instance, key_field)
        if value is None:
            raise RuntimeError(
                f"Cannot navigate relationship '{self._descriptor._attr_name}': "
                f"{source_model.__name__} is not saved yet (primary key "
                f"'{key_field}' is unset)."
            )
        return key_field, value

    def _target_key(self, target: Any) -> tuple[str, Any]:
        """Returns the target primary key property name and value."""
        from voyager_ogm.models import get_primary_key_field

        target_model = type(target)
        key_field = get_primary_key_field(target_model)
        if key_field is None:
            raise RuntimeError(
                f"Cannot connect relationship '{self._descriptor._attr_name}': "
                f"{target_model.__name__} declares no primary key."
            )
        value = _instance_value(target, key_field)
        if value is None:
            raise RuntimeError(
                f"Cannot connect relationship '{self._descriptor._attr_name}': "
                f"{target_model.__name__} is not saved yet (primary key "
                f"'{key_field}' is unset)."
            )
        return key_field, value

    def _validate_target(self, target: Any) -> type[Any]:
        """Validates that a connect/disconnect target is the declared model."""
        from voyager_ogm.models import Node

        if not isinstance(target, Node):
            raise TypeError(
                f"Relationship '{self._descriptor._attr_name}' target must be a Node "
                f"instance, got {type(target).__name__}"
            )
        target_model = self._descriptor.resolve()
        if not isinstance(target, target_model):
            raise TypeError(
                f"Relationship '{self._descriptor._attr_name}' targets "
                f"{target_model.__name__}, got {type(target).__name__}"
            )
        return target_model

    def _build_navigation_query_base(
        self, *, filters: tuple[Any, ...] = (), kwargs: Any = None
    ) -> tuple[Query, type[Node], str, str, tuple[tuple[str, str], ...]]:
        """Builds the MATCH/WHERE prefix for relationship navigation."""
        from voyager_ogm.models import _get_next_alias
        from voyager_ogm.query import Query

        target_model = cast("type[Node]", self._descriptor.resolve())
        source_key, source_value = self._source_key()
        target_alias = _get_next_alias(target_model.__name__)
        rel_alias = _get_next_alias("rel")
        columns = _projection_columns(target_model)

        query = Query()
        query._native.navigate_relationship(
            {
                "source": self._instance.alias,
                "source_labels": _model_labels(type(self._instance)),
                "source_key": source_key,
                "source_key_value": serialize_param_value(source_value),
                "rel_type": self._descriptor.rel_type,
                "direction": self._descriptor.direction,
                "rel_variable": rel_alias,
                "target": target_alias,
                "target_labels": _model_labels(target_model),
            }
        )
        predicates = list(filters)
        if kwargs:
            for name, value in kwargs.items():
                field = getattr(target_model, name)
                predicates.append(field == value)
        if predicates:
            bound = [
                _bind_predicate(predicate, target_model, target_alias, query)
                for predicate in predicates
            ]
            query.where(*bound)
        return query, target_model, target_alias, rel_alias, columns

    def _build_query(
        self, *, filters: tuple[Any, ...] = (), kwargs: Any = None
    ) -> tuple[Any, _NavigationProjection]:
        """Builds the navigation query and its target projection.

        The target node is projected as one column per declared scalar field,
        aliased by the model attribute. A named relationship variable is kept
        in the MATCH pattern because SQL/PGQ engines (notably DuckPGQ) require
        every pattern element to be bound to a variable.
        """
        query, _target_model, target_alias, _rel_alias, columns = self._build_navigation_query_base(
            filters=filters, kwargs=kwargs
        )
        query._native.return_()
        for attr, prop_name in columns:
            query._native.field(target_alias, prop_name, attr)
        return query, _NavigationProjection(target_alias, columns)

    def _build_edge_query(self) -> tuple[Query, _NavigationProjection, _EdgeProjection]:
        """Builds a navigation query projecting target fields, edge fields, and edge ID."""
        from voyager_ogm.expressions import FunctionExpr, IdentExpr
        from voyager_ogm.session import _metadata_id_fn_for_session

        rel_model = self._require_edge_model()
        query, _target_model, target_alias, rel_alias, target_columns = (
            self._build_navigation_query_base()
        )
        query._native.return_()
        for attr, prop_name in target_columns:
            query._native.field(target_alias, prop_name, attr)

        used_aliases = {attr for attr, _ in target_columns}
        edge_cols: list[tuple[str, str, str]] = []
        for attr, prop_name in _projection_columns(rel_model):
            col_alias = f"__voyager_rel_{attr}"
            idx = 0
            while col_alias in used_aliases:
                col_alias = f"__voyager_rel_{idx}_{attr}"
                idx += 1
            used_aliases.add(col_alias)
            edge_cols.append((attr, prop_name, col_alias))
            query._native.field(rel_alias, prop_name, col_alias)

        eid_alias: str | None = None
        meta_fn = _metadata_id_fn_for_session(self._session)
        if meta_fn is not None:
            candidate = "__voyager_rel_eid"
            while candidate in used_aliases:
                candidate = f"_{candidate}"
            used_aliases.add(candidate)
            eid_alias = candidate
            query._native.select_expr(
                FunctionExpr(meta_fn, [IdentExpr(rel_alias)]).to_spec(),
                eid_alias,
            )

        return (
            query,
            _NavigationProjection(target_alias, target_columns),
            _EdgeProjection(rel_model, tuple(edge_cols), eid_alias),
        )

    def _hydrate_target_record(
        self,
        record: Mapping[str, object],
        projection: _NavigationProjection,
        *,
        target_model: type[Node],
        key_attr: str | None,
        session: _SessionBase,
        decode: bool,
        lowered: dict[str, str],
    ) -> _T:
        attribute = self._descriptor._attr_name or ""
        props: dict[str, object] = {}
        for attr, _prop_name in projection.columns:
            column = attr if attr in record else lowered.get(attr.lower())
            if column is None:
                available = ", ".join(sorted(str(key) for key in record)) or "<none>"
                raise VoyagerError(
                    f"Cannot hydrate relationship '{attribute}': record for "
                    f"target '{projection.target_alias}' has no '{attr}' column "
                    f"(available columns: {available}).",
                    code="SCHEMA_ERROR",
                )
            value = record[column]
            props[attr] = _decode_age_scalar(value) if decode else value
        if key_attr is not None and props.get(key_attr) is None:
            raise VoyagerError(
                f"Cannot hydrate relationship '{attribute}': target column "
                f"'{key_attr}' is null, so the row has no {target_model.__name__} "
                "identity.",
                code="SCHEMA_ERROR",
            )
        instance = target_model(**props)
        if session.identity_map_enabled:
            registered = session.register(instance, key_field=key_attr, is_clean=True)
        else:
            registered = session._register_node_internal(
                instance,
                key_field=key_attr,
                is_clean=True,
                has_loaded_labels=(getattr(instance, "_loaded_labels", None) is not None),
                register_for_flush=False,
            )
        attach = getattr(registered, "_attach_session", None)
        if callable(attach):
            attach(session)
        return cast("_T", registered)

    def _hydrate(self, records: Any, projection: _NavigationProjection) -> list[_T]:
        """Hydrates target model instances through the session identity map.

        Every row must be a mapping with one column per projected attribute. A
        non-mapping row, a missing alias, or a row with no primary key raises a
        clear error instead of silently dropping the row. A target already in the
        identity map is returned unchanged with its pending edits intact.

        Args:
            records: Executed result rows.
            projection: Target alias and projected attribute columns.

        Returns:
            Hydrated target instances.
        """
        from voyager_ogm.models import get_primary_key_field

        target_model = cast("type[Node]", self._descriptor.resolve())
        session = cast("_SessionBase", self._session)
        attribute = self._descriptor._attr_name or ""
        decode = _is_age_dialect(session.dialect)
        primary_key = get_primary_key_field(target_model)
        key_attr = _property_attr(target_model, primary_key) if primary_key is not None else None
        hydrated: list[_T] = []
        for record in records:
            if not isinstance(record, Mapping):
                raise VoyagerError(
                    f"Cannot hydrate relationship '{attribute}': expected each row "
                    f"to be a mapping, got {type(record).__name__}.",
                    code="SCHEMA_ERROR",
                )
            lowered = {str(key).lower(): key for key in record if isinstance(key, str)}
            hydrated.append(
                self._hydrate_target_record(
                    record,
                    projection,
                    target_model=target_model,
                    key_attr=key_attr,
                    session=session,
                    decode=decode,
                    lowered=lowered,
                )
            )
        return hydrated

    def _hydrate_with_edges(
        self,
        records: Sequence[object],
        target_projection: _NavigationProjection,
        edge_projection: _EdgeProjection,
    ) -> list[tuple[_T, Relationship]]:
        """Hydrates ``(target, edge)`` pairs through node and relationship identity maps."""
        from voyager_ogm.entities import GraphRelationship
        from voyager_ogm.models import get_primary_key_field
        from voyager_ogm.session import _decode_metadata_eid

        target_model = cast("type[Node]", self._descriptor.resolve())
        session = cast("_SessionBase", self._session)
        attribute = self._descriptor._attr_name or ""
        dialect = str(getattr(session, "dialect", "") or "").strip().lower()
        decode = _is_age_dialect(dialect)
        explicit_sql_nulls = dialect in _EXPLICIT_SQL_NULL_DIALECTS
        is_falkordb = bool(
            callable(getattr(session, "_targets_falkordb", None)) and session._targets_falkordb()
        ) or dialect in {"falkordb", "falkor"}
        primary_key = get_primary_key_field(target_model)
        key_attr = _property_attr(target_model, primary_key) if primary_key is not None else None
        rel_type = (
            getattr(edge_projection.rel_model, "__type__", "")
            or edge_projection.rel_model.__name__.upper()
        )

        pairs: list[tuple[_T, Relationship]] = []
        for record in records:
            if not isinstance(record, Mapping):
                raise VoyagerError(
                    f"Cannot hydrate relationship '{attribute}': expected each row "
                    f"to be a mapping, got {type(record).__name__}.",
                    code="SCHEMA_ERROR",
                )
            lowered = {str(key).lower(): key for key in record if isinstance(key, str)}
            target_obj = self._hydrate_target_record(
                record,
                target_projection,
                target_model=target_model,
                key_attr=key_attr,
                session=session,
                decode=decode,
                lowered=lowered,
            )
            raw_edge: dict[str, object] = {}
            for attr, _prop_name, col_alias in edge_projection.columns:
                column = col_alias if col_alias in record else lowered.get(col_alias.lower())
                if column is None:
                    available = ", ".join(sorted(str(key) for key in record)) or "<none>"
                    raise VoyagerError(
                        f"Cannot hydrate relationship '{attribute}': record has no "
                        f"'{col_alias}' column (available columns: {available}).",
                        code="SCHEMA_ERROR",
                    )
                val = record[column]
                raw_edge[attr] = _decode_age_scalar(val) if decode else val
            if explicit_sql_nulls:
                edge_props = raw_edge
            else:
                edge_props = {attr: val for attr, val in raw_edge.items() if val is not None}

            element_id: str | None = None
            raw_id: int | str | None = None
            if edge_projection.eid_alias is not None:
                eid_col = (
                    edge_projection.eid_alias
                    if edge_projection.eid_alias in record
                    else lowered.get(edge_projection.eid_alias.lower())
                )
                if eid_col is not None:
                    element_id, raw_id = _decode_metadata_eid(
                        record[eid_col],
                        is_falkordb=is_falkordb,
                        is_age=decode,
                    )

            graph_rel = GraphRelationship(
                id=raw_id,
                element_id=element_id,
                type=rel_type,
                properties=edge_props,
            )
            hydrated_rel = session._hydrate_graph_relationship(
                graph_rel,
                explicit_model=edge_projection.rel_model,
            )
            pairs.append((target_obj, cast("Relationship", hydrated_rel)))
        return pairs

    def connect(self, target: Any, properties: dict[str, Any] | None = None) -> None:
        """Stages a connect operation, written on ``session.flush()``."""
        session = self._session
        _require_relationship_write_support(session, self._descriptor._attr_name or "")
        target_model = self._validate_target(target)
        self._source_key()
        self._target_key(target)
        self._session._stage_relationship(
            _PendingRelationship(
                action="connect",
                source=self._instance,
                descriptor=self._descriptor,
                target_model=target_model,
                target=target,
                properties=dict(properties) if properties else None,
            )
        )

    def disconnect(self, target: Any) -> None:
        """Stages a disconnect operation, written on ``session.flush()``."""
        session = self._session
        _require_relationship_write_support(session, self._descriptor._attr_name or "")
        target_model = self._validate_target(target)
        self._source_key()
        self._target_key(target)
        self._session._stage_relationship(
            _PendingRelationship(
                action="disconnect",
                source=self._instance,
                descriptor=self._descriptor,
                target_model=target_model,
                target=target,
                properties=None,
            )
        )


class RelationshipManager(_RelationshipManagerBase[_T]):
    """Synchronous manager for a relationship attribute on one node instance.

    ``.all()``, ``.first()``, ``.one()``, ``.with_edges()``, and ``.filter(...)``
    execute explicitly and hydrate target nodes through the session identity map.
    With ``enable_identity_map=False``, targets are attached to the session but
    not registered for flush. When an eager-load cache entry is present,
    ``.all()``, ``.first()``, ``.one()``, and ``.with_edges()`` return it without
    I/O unless ``refresh=True``. ``.connect(...)`` and ``.disconnect(...)``
    stage operations written by ``session.flush()``.

    Automatic cache invalidation covers flushing staged ``connect(...)`` /
    ``disconnect(...)`` operations, ``session.clear()``, ``session.evict(...)``,
    and transaction or unit-of-work ``rollback()``. Bulk ingestion
    (``session.run_bulk(...)``, ``session.bulk_create_relationships(...)``),
    ``Query.create(...)`` / ``Query.merge(...)`` / ``Query.delete(...)``, and raw
    ``session.execute(...)`` writes do not invalidate the cache; use
    ``.all(refresh=True)`` (or ``.with_edges(refresh=True)``) or
    ``session.clear()`` after such writes.
    """

    def all(self, *, refresh: bool = False) -> list[_T]:
        """Executes the navigation query and returns hydrated target instances.

        Returns the cached eager-loaded targets without I/O when present unless
        ``refresh=True``. Automatic invalidation runs on ``session.flush()`` of
        staged ``connect``/``disconnect``, ``session.clear()``, ``session.evict()``,
        and rollback, but not after bulk ingestion, ``Query.create`` /
        ``Query.merge`` / ``Query.delete``, or raw ``session.execute(...)``; use
        ``.all(refresh=True)`` or ``session.clear()`` after such writes.
        """
        entry = self._get_loaded_entry()
        if not refresh and entry is not None:
            return list(cast("tuple[_T, ...]", entry.items))
        query, projection = self._build_query()
        items = self._hydrate(self._session.execute(query), projection)
        if entry is not None:
            self._set_loaded_entry(items)
        return items

    def first(self, *, refresh: bool = False) -> _T | None:
        """Returns the first target instance or None."""
        items = self.all(refresh=refresh)
        return items[0] if items else None

    def one(self, *, refresh: bool = False) -> _T | None:
        """Returns the single target instance or None; raises SCHEMA_ERROR if >1."""
        return self._one_result(self.all(refresh=refresh))

    def with_edges(self, *, refresh: bool = False) -> list[tuple[_T, Relationship]]:
        """Returns ``(target, edge)`` pairs hydrated through the session identity maps.

        Returns the cached eager-loaded pairs without I/O when present unless
        ``refresh=True``. Automatic invalidation runs on ``session.flush()`` of
        staged ``connect``/``disconnect``, ``session.clear()``, ``session.evict()``,
        and rollback, but not after bulk ingestion, ``Query.create`` /
        ``Query.merge`` / ``Query.delete``, or raw ``session.execute(...)``; use
        ``.all(refresh=True)``, ``.with_edges(refresh=True)``, or
        ``session.clear()`` after such writes.
        """
        from voyager_ogm.session import _needs_product_probe_for_metadata

        self._require_edge_model()
        entry = self._get_loaded_entry()
        if not refresh and entry is not None:
            if entry.edges is not None:
                return list(cast("tuple[tuple[_T, Relationship], ...]", entry.edges))
            if not entry.items:
                return []
        if _needs_product_probe_for_metadata(self._session):
            self._session._probe_server_product_sync()
        query, target_proj, edge_proj = self._build_edge_query()
        records = self._session.execute(query)
        pairs = self._hydrate_with_edges(records, target_proj, edge_proj)
        if entry is not None:
            self._set_loaded_entry([target for target, _ in pairs], edges=pairs)
        return pairs

    def filter(self, *predicates: Any, **kwargs: Any) -> list[_T]:
        """Executes a filtered navigation query and returns hydrated targets.

        Args:
            *predicates: Fluent predicates, e.g. ``Person.age >= 18``.
            **kwargs: Property equality filters on the target model.

        Returns:
            Hydrated target instances.
        """
        query, projection = self._build_query(filters=predicates, kwargs=kwargs)
        return self._hydrate(self._session.execute(query), projection)


class AsyncRelationshipManager(_RelationshipManagerBase[_T]):
    """Manager for a relationship attribute bound to an ``AsyncSession``.

    ``.all()``, ``.first()``, ``.one()``, ``.with_edges()``, and ``.filter(...)``
    are awaitable; staging of connect and disconnect is identical to the
    synchronous manager and is written by ``await session.flush()``. With
    ``enable_identity_map=False``, targets are attached to the session but not
    registered for flush.

    Automatic cache invalidation covers flushing staged ``connect(...)`` /
    ``disconnect(...)`` operations, ``session.clear()``, ``session.evict(...)``,
    and transaction or unit-of-work ``rollback()``. Bulk ingestion
    (``session.run_bulk(...)``, ``session.bulk_create_relationships(...)``),
    ``Query.create(...)`` / ``Query.merge(...)`` / ``Query.delete(...)``, and raw
    ``session.execute(...)`` writes do not invalidate the cache; use
    ``await ...all(refresh=True)`` (or ``await ...with_edges(refresh=True)``) or
    ``session.clear()`` after such writes.
    """

    @property
    def _async_session(self) -> AsyncSession:
        return cast("AsyncSession", self._session)

    async def all(self, *, refresh: bool = False) -> list[_T]:
        """Asynchronously executes the navigation query and hydrates targets.

        Returns the cached eager-loaded targets without I/O when present unless
        ``refresh=True``. Automatic invalidation runs on ``await session.flush()``
        of staged ``connect``/``disconnect``, ``session.clear()``,
        ``session.evict()``, and rollback, but not after bulk ingestion,
        ``Query.create`` / ``Query.merge`` / ``Query.delete``, or raw
        ``session.execute(...)``; use ``await ...all(refresh=True)`` or
        ``session.clear()`` after such writes.
        """
        entry = self._get_loaded_entry()
        if not refresh and entry is not None:
            return list(cast("tuple[_T, ...]", entry.items))
        query, projection = self._build_query()
        records = await self._async_session.execute(query)
        items = self._hydrate(records, projection)
        if entry is not None:
            self._set_loaded_entry(items)
        return items

    async def first(self, *, refresh: bool = False) -> _T | None:
        """Asynchronously returns the first target instance or None."""
        items = await self.all(refresh=refresh)
        return items[0] if items else None

    async def one(self, *, refresh: bool = False) -> _T | None:
        """Asynchronously returns the single target instance or None; raises if >1."""
        return self._one_result(await self.all(refresh=refresh))

    async def with_edges(self, *, refresh: bool = False) -> list[tuple[_T, Relationship]]:
        """Asynchronously returns ``(target, edge)`` pairs hydrated through identity maps.

        Returns the cached eager-loaded pairs without I/O when present unless
        ``refresh=True``. Automatic invalidation runs on ``await session.flush()``
        of staged ``connect``/``disconnect``, ``session.clear()``,
        ``session.evict()``, and rollback, but not after bulk ingestion,
        ``Query.create`` / ``Query.merge`` / ``Query.delete``, or raw
        ``session.execute(...)``; use ``await ...all(refresh=True)``,
        ``await ...with_edges(refresh=True)``, or ``session.clear()`` after such
        writes.
        """
        from voyager_ogm.session import _needs_product_probe_for_metadata

        self._require_edge_model()
        entry = self._get_loaded_entry()
        if not refresh and entry is not None:
            if entry.edges is not None:
                return list(cast("tuple[tuple[_T, Relationship], ...]", entry.edges))
            if not entry.items:
                return []
        if _needs_product_probe_for_metadata(self._async_session):
            await self._async_session._probe_server_product_async()
        query, target_proj, edge_proj = self._build_edge_query()
        records = await self._async_session.execute(query)
        pairs = self._hydrate_with_edges(records, target_proj, edge_proj)
        if entry is not None:
            self._set_loaded_entry([target for target, _ in pairs], edges=pairs)
        return pairs

    async def filter(self, *predicates: Any, **kwargs: Any) -> list[_T]:
        """Asynchronously executes a filtered navigation query."""
        query, projection = self._build_query(filters=predicates, kwargs=kwargs)
        records = await self._async_session.execute(query)
        return self._hydrate(records, projection)


def _relationship_query_for_operation(operation: _PendingRelationship, use_batch: bool) -> Any:
    """Builds the native connect or disconnect query for one operation group."""
    from voyager_ogm.models import _get_next_alias
    from voyager_ogm.query import Query

    descriptor: RelationshipDescriptor[Any] = cast(
        RelationshipDescriptor[Any], operation.descriptor
    )
    target_model = operation.target_model
    source_key, source_value = _relationship_key(operation.source)
    query = Query()
    source_alias = operation.source.alias
    target_alias = _get_next_alias(target_model.__name__)
    target_key, target_value = _relationship_key(operation.target)
    spec: dict[str, Any] = {
        "source": source_alias,
        "source_labels": _model_labels(type(operation.source)),
        "source_key": source_key,
        "source_key_value": serialize_param_value(source_value),
        "target": target_alias,
        "target_labels": _model_labels(target_model),
        "target_key": target_key,
        "rel_type": descriptor.rel_type,
        "direction": descriptor.direction,
    }
    rel_alias = _get_next_alias("rel")
    property_model = descriptor.resolved_model
    if use_batch:
        spec.update(
            {
                "properties": _property_pairs(operation.properties, property_model),
                "rel_variable": rel_alias if operation.action == "disconnect" else None,
                "batch_param": "targets",
                "row_alias": "target_key",
            }
        )
        query._native.relationship_batch(spec)
        return query

    spec["target_key_value"] = serialize_param_value(target_value)
    if operation.action == "connect":
        spec["properties"] = _property_pairs(operation.properties, property_model)
        query._native.connect_relationship(spec)
    else:
        spec["rel_variable"] = rel_alias
        query._native.disconnect_relationship(spec)
    return query


def _relationship_key(instance: Any) -> tuple[str, Any]:
    """Returns an instance's primary key property name and value."""
    from voyager_ogm.models import get_primary_key_field

    key_field = get_primary_key_field(type(instance))
    if key_field is None:
        raise RuntimeError(
            f"{type(instance).__name__} declares no primary key; cannot connect or disconnect it."
        )
    value = _instance_value(instance, key_field)
    if value is None:
        raise RuntimeError(
            f"{type(instance).__name__} is not saved yet (primary key '{key_field}' is unset)."
        )
    return key_field, value


def _property_pairs(
    properties: dict[str, Any] | None, model: type[Any] | None = None
) -> list[tuple[str, Any]]:
    """Converts a property mapping to native literal pairs.

    When the relationship model is known, attribute names are mapped to their
    declared database property names (``Field(name="since_year")``). Keys that
    are already database property names pass through unchanged.
    """
    if not properties:
        return []
    names: dict[str, str] = {}
    if model is not None:
        for attr, field_desc in getattr(model, "_schema_fields", {}).items():
            names[attr] = getattr(field_desc, "name", None) or attr
    return [
        (names.get(name, name), serialize_param_value(value)) for name, value in properties.items()
    ]


def _group_operations(
    operations: list[_PendingRelationship],
) -> list[list[_PendingRelationship]]:
    """Groups consecutive operations that can share one batched statement."""
    groups: list[list[_PendingRelationship]] = []
    for operation in operations:
        if groups:
            group = groups[-1]
            first = group[0]
            same = (
                first.action == operation.action
                and first.source is operation.source
                and first.descriptor is operation.descriptor
                and first.target_model is operation.target_model
                and first.properties == operation.properties
            )
            if same:
                group.append(operation)
                continue
        groups.append([operation])
    return groups


def _directions_overlap(source_dir: str, candidate_dir: str, *, same_side: bool) -> bool:
    if source_dir == "undirected" or candidate_dir == "undirected":
        return True
    if same_side:
        return source_dir == candidate_dir
    return (source_dir == "outgoing" and candidate_dir == "incoming") or (
        source_dir == "incoming" and candidate_dir == "outgoing"
    )


def _invalidate_matching_cache(
    entity: object,
    *,
    rel_type: str,
    direction: str,
    same_side: bool,
    exact_attr: str | None = None,
) -> None:
    cache = getattr(entity, "_loaded_relationships", None)
    if not isinstance(cache, dict) or not cache:
        return
    if exact_attr:
        cache.pop(exact_attr, None)
    descriptors = getattr(type(entity), "_schema_relationships", None)
    if not isinstance(descriptors, dict):
        return
    for attr_name, desc in descriptors.items():
        if desc.rel_type == rel_type and _directions_overlap(
            direction, desc.direction, same_side=same_side
        ):
            cache.pop(attr_name, None)


def _identity_mapped_matches(session: object, entity: object) -> list[object]:
    if session is None or not getattr(session, "_enable_identity_map", False):
        return []
    node_map_keys = getattr(session, "_node_map_keys", None)
    if not callable(node_map_keys):
        return []
    from voyager_ogm.models import Node

    if not isinstance(entity, Node):
        return []
    typed_session = cast("_SessionBase", session)
    primary_key, pk_index_key = typed_session._node_map_keys(entity)
    matches: list[object] = []
    seen_ids = {id(entity)}
    candidates: list[object | None] = []
    if primary_key is not None:
        candidates.append(typed_session._node_identity_map.get(primary_key))
    if pk_index_key is not None:
        candidates.append(typed_session._node_pk_index.get(pk_index_key))
        candidates.append(typed_session._node_identity_map.get(("pk", *pk_index_key)))
    for candidate in candidates:
        if candidate is not None and id(candidate) not in seen_ids:
            seen_ids.add(id(candidate))
            matches.append(candidate)
    return matches


def _invalidate_caches_for_group(
    group: Sequence[_PendingRelationship], *, session: object = None
) -> None:
    for op in group:
        descriptor = cast("RelationshipDescriptor[object]", op.descriptor)
        attr = descriptor._attr_name
        for source_obj in (op.source, *_identity_mapped_matches(session, op.source)):
            _invalidate_matching_cache(
                source_obj,
                rel_type=descriptor.rel_type,
                direction=descriptor.direction,
                same_side=True,
                exact_attr=attr,
            )
        for target_obj in (op.target, *_identity_mapped_matches(session, op.target)):
            _invalidate_matching_cache(
                target_obj,
                rel_type=descriptor.rel_type,
                direction=descriptor.direction,
                same_side=False,
            )


def _remove_executed_group(
    operations: list[_PendingRelationship], group: list[_PendingRelationship]
) -> None:
    """Removes successfully executed operations so a retry does not repeat them."""
    executed = {id(operation) for operation in group}
    operations[:] = [operation for operation in operations if id(operation) not in executed]


def flush_pending_relationships(session: Any, operations: list[_PendingRelationship]) -> list[Any]:
    """Executes staged relationship operations and returns execution results.

    Operations on the same source, descriptor, target model and properties are
    coalesced into one batched statement; everything else runs individually.
    Each successful group is removed from ``operations`` so a retry after a
    partial failure does not recreate edges that already committed.
    """
    results: list[Any] = []
    for group in _group_operations(list(operations)):
        if len(group) > 1:
            query = _relationship_query_for_operation(group[0], use_batch=True)
            target_keys = [_relationship_key(op.target)[1] for op in group]
            params = {"targets": [serialize_param_value(key) for key in target_keys]}
            results.append(session.execute(query, params))
        else:
            query = _relationship_query_for_operation(group[0], use_batch=False)
            results.append(session.execute(query))
        _invalidate_caches_for_group(group, session=session)
        _remove_executed_group(operations, group)
    return results


async def async_flush_pending_relationships(
    session: Any, operations: list[_PendingRelationship]
) -> list[Any]:
    """Asynchronously executes staged relationship operations."""
    results: list[Any] = []
    for group in _group_operations(list(operations)):
        if len(group) > 1:
            query = _relationship_query_for_operation(group[0], use_batch=True)
            target_keys = [_relationship_key(op.target)[1] for op in group]
            params = {"targets": [serialize_param_value(key) for key in target_keys]}
            results.append(await session.execute(query, params))
        else:
            query = _relationship_query_for_operation(group[0], use_batch=False)
            results.append(await session.execute(query))
        _invalidate_caches_for_group(group, session=session)
        _remove_executed_group(operations, group)
    return results
