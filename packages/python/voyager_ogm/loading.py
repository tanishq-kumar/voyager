"""Eager relationship loading (``selectinload``) for Voyager OGM queries."""

from __future__ import annotations

import typing
from collections.abc import Hashable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Generic, TypeVar, cast, overload

from voyager_ogm._voyager_rs import VoyagerError
from voyager_ogm.entities import GraphNode, GraphRelationship
from voyager_ogm.errors import VoyagerInputValueError
from voyager_ogm.types import serialize_param_value

if typing.TYPE_CHECKING:
    from voyager_ogm._voyager_rs import _SelectInLoadSpec
    from voyager_ogm.models import Node, Relationship
    from voyager_ogm.query import Query
    from voyager_ogm.relationships import RelationshipDescriptor
    from voyager_ogm.session import AsyncSession, Session, _SessionBase

__all__ = [
    "LoadOption",
    "selectinload",
]

_OwnerT = TypeVar("_OwnerT", bound="Node", covariant=True)
_TargetT = TypeVar("_TargetT", bound="Node", covariant=True)
_NextT = TypeVar("_NextT", bound="Node")


@dataclass(frozen=True, slots=True)
class _LoadStep:
    """One validated hop inside a ``LoadOption`` path."""

    attr: str
    descriptor: RelationshipDescriptor[Node] | None
    batch_size: int


def _validate_batch_size(batch_size: object) -> int:
    if isinstance(batch_size, bool) or not isinstance(batch_size, int) or batch_size <= 0:
        raise VoyagerInputValueError(
            f"selectinload batch_size must be a positive integer, got {batch_size!r}",
            code="INVALID_INPUT",
        )
    return batch_size


def _parse_selectin_steps(
    relationship: RelationshipDescriptor[_NextT] | str,
    *,
    batch_size: int,
) -> tuple[_LoadStep, ...]:
    from voyager_ogm.relationships import RelationshipDescriptor

    validated_batch = _validate_batch_size(batch_size)
    if isinstance(relationship, RelationshipDescriptor):
        attr_name = relationship._attr_name
        owner = relationship._owner
        if not attr_name or owner is None:
            raise VoyagerError(
                "selectinload() requires a RelationshipDescriptor bound to a Node model class",
                code="SCHEMA_ERROR",
            )
        return (
            _LoadStep(
                attr=attr_name,
                descriptor=cast("RelationshipDescriptor[Node]", relationship),
                batch_size=validated_batch,
            ),
        )
    if isinstance(relationship, str):
        if not relationship or relationship.strip() != relationship:
            raise VoyagerInputValueError(
                "selectinload path must be a non-empty dotted attribute string without "
                f"surrounding whitespace, got {relationship!r}",
                code="INVALID_INPUT",
            )
        parts = relationship.split(".")
        if any(not part or not part.isidentifier() for part in parts):
            raise VoyagerInputValueError(
                f"Invalid selectinload relationship path {relationship!r}: each segment "
                "must be a valid attribute identifier",
                code="INVALID_INPUT",
            )
        return tuple(
            _LoadStep(attr=part, descriptor=None, batch_size=validated_batch) for part in parts
        )
    raise VoyagerInputValueError(
        "selectinload() expects a RelationshipDescriptor or dotted path string, "
        f"got {type(relationship).__name__}",
        code="INVALID_INPUT",
    )


@dataclass(frozen=True, slots=True)
class LoadOption(Generic[_OwnerT, _TargetT]):
    """Immutable eager-loading option passed to ``BoundQuery.options(...)``."""

    _steps: tuple[_LoadStep, ...]

    @property
    def path(self) -> tuple[str, ...]:
        """Attribute names along this eager-loading path."""
        return tuple(step.attr for step in self._steps)

    @property
    def batch_size(self) -> int:
        """Batch size configured on the final step of this option."""
        return self._steps[-1].batch_size

    @overload
    def selectinload(
        self,
        relationship: RelationshipDescriptor[_NextT],
        *,
        batch_size: int = 1000,
    ) -> LoadOption[_OwnerT, _NextT]: ...

    @overload
    def selectinload(
        self,
        relationship: str,
        *,
        batch_size: int = 1000,
    ) -> LoadOption[_OwnerT, Node]: ...

    def selectinload(
        self,
        relationship: RelationshipDescriptor[_NextT] | str,
        *,
        batch_size: int = 1000,
    ) -> LoadOption[_OwnerT, _NextT] | LoadOption[_OwnerT, Node]:
        """Chains another eager-loaded relationship hop onto this option."""
        steps = _parse_selectin_steps(relationship, batch_size=batch_size)
        return LoadOption(self._steps + steps)

    def __repr__(self) -> str:
        joined = ".".join(self.path)
        return f"LoadOption(path={joined!r}, batch_size={self.batch_size})"


@overload
def selectinload(
    relationship: RelationshipDescriptor[_NextT],
    *,
    batch_size: int = 1000,
) -> LoadOption[Node, _NextT]: ...


@overload
def selectinload(
    relationship: str,
    *,
    batch_size: int = 1000,
) -> LoadOption[Node, Node]: ...


def selectinload(
    relationship: RelationshipDescriptor[_NextT] | str,
    *,
    batch_size: int = 1000,
) -> LoadOption[Node, _NextT] | LoadOption[Node, Node]:
    """Builds an immutable ``LoadOption`` for batched ``selectinload`` eager loading.

    With ``enable_identity_map=False``, ``selectinload`` still populates each
    returned parent and hop instance's per-instance relationship cache and
    terminates at the configured path depth, without cross-instance deduplication
    for shared targets or cycle back-edges; its hydrated targets and edges are
    attached to the session but not registered for flush.

    Args:
        relationship: A bound ``RelationshipDescriptor`` (for example ``Person.friends``)
            or a dotted relationship attribute path (for example ``"friends.employer"``).
        batch_size: Maximum number of distinct parent keys per ``WHERE ... IN $keys``
            follow-up batch query. Must be a positive integer.

    Returns:
        An immutable ``LoadOption`` ready to pass to ``BoundQuery.options(...)``.
    """
    return LoadOption(_parse_selectin_steps(relationship, batch_size=batch_size))


@dataclass(slots=True)
class _LoadTreeNode:
    """Merged prefix-tree node representing one unique relationship hop to fetch."""

    attr: str
    source_model: type[Node]
    source_key: str
    source_key_attr: str
    descriptor: RelationshipDescriptor[Node]
    target_model: type[Node]
    edge_model: type[Relationship] | None
    batch_size: int
    children: dict[str, _LoadTreeNode] = field(default_factory=dict)


def _require_source_key(model: type[Node], attr: str) -> tuple[str, str]:
    from voyager_ogm.models import get_primary_key_field
    from voyager_ogm.relationships import _property_attr

    key_prop = get_primary_key_field(model)
    if key_prop is None:
        raise VoyagerError(
            f"Cannot eager-load relationship '{attr}' on {model.__name__}: "
            f"{model.__name__} declares no Field(primary_key=True).",
            code="SCHEMA_ERROR",
            context={"model": model.__name__, "attribute": attr},
        )
    return key_prop, _property_attr(model, key_prop)


def _resolve_step_descriptor(
    source_model: type[Node],
    step: _LoadStep,
) -> tuple[RelationshipDescriptor[Node], type[Node], type[Relationship] | None]:
    from voyager_ogm.models import Node, Relationship
    from voyager_ogm.relationships import RelationshipDescriptor, _projection_columns

    schema_rels = getattr(source_model, "_schema_relationships", {})
    resolved_desc = schema_rels.get(step.attr)
    if not isinstance(resolved_desc, RelationshipDescriptor):
        raise VoyagerError(
            f"{source_model.__name__} has no declared relationship '{step.attr}'",
            code="SCHEMA_ERROR",
            context={"model": source_model.__name__, "attribute": step.attr},
        )
    if step.descriptor is not None:
        desc_owner = step.descriptor._owner
        if desc_owner is None or not issubclass(source_model, desc_owner):
            owner_name = desc_owner.__name__ if desc_owner is not None else "<unbound>"
            raise VoyagerError(
                f"Relationship '{owner_name}.{step.attr}' cannot be eager-loaded from "
                f"{source_model.__name__}",
                code="SCHEMA_ERROR",
                context={
                    "expected_owner": owner_name,
                    "actual_model": source_model.__name__,
                    "attribute": step.attr,
                },
            )
        if resolved_desc is not step.descriptor:
            raise VoyagerError(
                f"Relationship '{desc_owner.__name__}.{step.attr}' is overridden on "
                f"{source_model.__name__}; pass {source_model.__name__}.{step.attr} instead",
                code="SCHEMA_ERROR",
                context={
                    "expected_owner": desc_owner.__name__,
                    "actual_model": source_model.__name__,
                    "attribute": step.attr,
                },
            )
    try:
        target_cls = resolved_desc.resolve()
        edge_cls = resolved_desc.resolved_model
    except (LookupError, TypeError, ValueError) as exc:
        raise VoyagerError(
            f"Cannot resolve relationship '{source_model.__name__}.{step.attr}': {exc}",
            code="SCHEMA_ERROR",
            context={"model": source_model.__name__, "attribute": step.attr},
        ) from exc
    if not isinstance(target_cls, type) or not issubclass(target_cls, Node) or target_cls is Node:
        raise VoyagerError(
            f"Relationship '{source_model.__name__}.{step.attr}' target must be a Node subclass, "
            f"got {target_cls!r}",
            code="SCHEMA_ERROR",
            context={"model": source_model.__name__, "attribute": step.attr},
        )
    if not _projection_columns(target_cls):
        raise VoyagerError(
            f"Cannot eager-load relationship '{source_model.__name__}.{step.attr}': "
            f"target model {target_cls.__name__} declares no scalar fields.",
            code="SCHEMA_ERROR",
            context={
                "model": source_model.__name__,
                "attribute": step.attr,
                "target_model": target_cls.__name__,
            },
        )
    typed_edge = (
        cast("type[Relationship]", edge_cls)
        if isinstance(edge_cls, type) and issubclass(edge_cls, Relationship)
        else None
    )
    return cast("RelationshipDescriptor[Node]", resolved_desc), target_cls, typed_edge


def build_load_tree(
    root_model: type[Node],
    options: Sequence[LoadOption[Node, Node]],
) -> dict[str, _LoadTreeNode]:
    """Validates and merges ``options`` into a prefix tree rooted at ``root_model``."""
    roots: dict[str, _LoadTreeNode] = {}
    for option in options:
        if not isinstance(option, LoadOption):
            raise VoyagerInputValueError(
                f"options() expects LoadOption instances from selectinload(), got {type(option).__name__}",
                code="INVALID_INPUT",
            )
        if not option._steps:
            raise VoyagerInputValueError("LoadOption path cannot be empty", code="INVALID_INPUT")
        current_model = root_model
        current_map = roots
        for step in option._steps:
            descriptor, target_model, edge_model = _resolve_step_descriptor(current_model, step)
            source_key, source_key_attr = _require_source_key(current_model, step.attr)
            existing = current_map.get(step.attr)
            if existing is None:
                existing = _LoadTreeNode(
                    attr=step.attr,
                    source_model=current_model,
                    source_key=source_key,
                    source_key_attr=source_key_attr,
                    descriptor=descriptor,
                    target_model=target_model,
                    edge_model=edge_model,
                    batch_size=step.batch_size,
                )
                current_map[step.attr] = existing
            else:
                existing.batch_size = min(existing.batch_size, step.batch_size)
            current_model = existing.target_model
            current_map = existing.children
    return roots


@dataclass(frozen=True, slots=True)
class _CompiledStepPlan:
    """Compiled ``SelectInLoadSpec`` query and column plan for one tree hop."""

    node: _LoadTreeNode
    query: Query
    source_key_alias: str
    target_columns: tuple[tuple[str, str, str], ...]
    model_column_map: dict[type[Node], tuple[tuple[str, str, str], ...]]
    required_base_attrs: frozenset[str]
    edge_columns: tuple[tuple[str, str, str], ...]
    target_eid_alias: str | None
    target_labels_alias: str | None
    edge_eid_alias: str | None
    supports_labels: bool


def _pick_unique_alias(candidate: str, used: set[str]) -> str:
    alias = candidate
    while alias in used:
        alias = f"_{alias}"
    used.add(alias)
    return alias


def _build_step_plan(session: _SessionBase, node: _LoadTreeNode) -> _CompiledStepPlan:
    from voyager_ogm.query import Query
    from voyager_ogm.relationships import _model_labels, _projection_columns
    from voyager_ogm.session import (
        _metadata_id_fn_for_session,
        _polymorphic_projection_plan,
        _set_query_hidden_columns,
    )

    supports_labels = _metadata_id_fn_for_session(session) is not None
    poly_cols, model_column_map = _polymorphic_projection_plan(
        node.target_model,
        include_subclasses=supports_labels,
    )
    required_base_attrs = frozenset(attr for attr, _ in _projection_columns(node.target_model))
    used_aliases = {alias for _, _, alias in poly_cols} | {prop for _, prop, _ in poly_cols}
    source_key_alias = _pick_unique_alias("__voyager_src_key", used_aliases)

    edge_cols: list[tuple[str, str, str]] = []
    if node.edge_model is not None:
        for attr, prop_name in _projection_columns(node.edge_model):
            col_alias = f"__voyager_rel_{attr}"
            idx = 0
            while col_alias in used_aliases:
                col_alias = f"__voyager_rel_{idx}_{attr}"
                idx += 1
            used_aliases.add(col_alias)
            edge_cols.append((attr, prop_name, col_alias))

    target_eid_alias: str | None = None
    target_labels_alias: str | None = None
    edge_eid_alias: str | None = None
    hidden_aliases: list[str] = []
    if supports_labels:
        target_eid_alias = _pick_unique_alias("__voyager_dst_eid", used_aliases)
        target_labels_alias = _pick_unique_alias("__voyager_dst_labels", used_aliases)
        hidden_aliases.extend((target_eid_alias, target_labels_alias))
        if node.edge_model is not None:
            edge_eid_alias = _pick_unique_alias("__voyager_rel_eid", used_aliases)
            hidden_aliases.append(edge_eid_alias)

    spec: _SelectInLoadSpec = {
        "source_variable": "src",
        "source_labels": _model_labels(node.source_model),
        "source_key": node.source_key,
        "source_key_alias": source_key_alias,
        "keys_param": "keys",
        "rel_type": node.descriptor.rel_type,
        "direction": node.descriptor.direction,
        "rel_variable": "rel",
        "target_variable": "dst",
        "target_labels": _model_labels(node.target_model),
        "target_columns": [(prop_name, alias) for _attr, prop_name, alias in poly_cols],
        "edge_columns": [(prop_name, alias) for _attr, prop_name, alias in edge_cols],
        "target_element_id_alias": target_eid_alias,
        "target_labels_alias": target_labels_alias,
        "edge_element_id_alias": edge_eid_alias,
    }
    query = Query()
    query._native.selectin_relationship(spec)
    if hidden_aliases:
        _set_query_hidden_columns(query, tuple(hidden_aliases))
    return _CompiledStepPlan(
        node=node,
        query=query,
        source_key_alias=source_key_alias,
        target_columns=poly_cols,
        model_column_map=model_column_map,
        required_base_attrs=required_base_attrs,
        edge_columns=tuple(edge_cols),
        target_eid_alias=target_eid_alias,
        target_labels_alias=target_labels_alias,
        edge_eid_alias=edge_eid_alias,
        supports_labels=supports_labels,
    )


def _hashable_parent_key(value: object, model: type[Node], attr: str) -> object:
    if value is None:
        raise VoyagerError(
            f"Cannot eager-load '{attr}' on {model.__name__}: primary key value is None.",
            code="SCHEMA_ERROR",
            context={"model": model.__name__, "attribute": attr},
        )
    if not isinstance(value, Hashable):
        raise VoyagerError(
            f"Cannot eager-load '{attr}' on {model.__name__}: primary key {value!r} is unhashable.",
            code="SCHEMA_ERROR",
            context={"model": model.__name__, "attribute": attr},
        )
    try:
        hash(value)
    except TypeError as exc:
        raise VoyagerError(
            f"Cannot eager-load '{attr}' on {model.__name__}: primary key {value!r} is unhashable.",
            code="SCHEMA_ERROR",
            context={"model": model.__name__, "attribute": attr},
        ) from exc
    return value


def _collect_parent_batches(
    parents: Sequence[Node],
    node: _LoadTreeNode,
) -> tuple[dict[object, list[Node]], list[list[object]]]:
    from voyager_ogm.relationships import _instance_value

    parents_by_key: dict[object, list[Node]] = {}
    ordered_keys: list[object] = []
    for parent in parents:
        raw_val = _instance_value(parent, node.source_key)
        key = _hashable_parent_key(raw_val, type(parent), node.attr)
        bucket = parents_by_key.get(key)
        if bucket is None:
            parents_by_key[key] = [parent]
            ordered_keys.append(key)
        else:
            bucket.append(parent)
    batches = [
        [serialize_param_value(k) for k in ordered_keys[i : i + node.batch_size]]
        for i in range(0, len(ordered_keys), node.batch_size)
    ]
    return parents_by_key, batches


def _should_decode_age_scalars(session: _SessionBase, is_age: bool) -> bool:
    if not is_age:
        return False
    if getattr(session, "_is_explicit_mock", False):
        return True
    if getattr(session, "_native_client", None) is not None:
        return False
    bridge = getattr(session, "_bridge", None)
    return type(bridge).__name__ not in {"PostgresBridge", "AsyncPostgresBridge"}


def _hydrate_step_rows(
    session: _SessionBase,
    plan: _CompiledStepPlan,
    rows: Sequence[object],
    parents_by_key: Mapping[object, Sequence[Node]],
) -> list[Node]:
    from voyager_ogm.models import Relationship
    from voyager_ogm.relationships import (
        _EXPLICIT_SQL_NULL_DIALECTS,
        _decode_age_scalar,
        _is_age_dialect,
        _projection_columns,
    )
    from voyager_ogm.session import _decode_metadata_eid, _decode_metadata_labels

    node = plan.node
    dialect = str(getattr(session, "dialect", "") or "").strip().lower()
    is_age = _is_age_dialect(dialect)
    decode_scalars = _should_decode_age_scalars(session, is_age)
    explicit_sql_nulls = dialect in _EXPLICIT_SQL_NULL_DIALECTS
    is_falkordb = bool(
        callable(getattr(session, "_targets_falkordb", None)) and session._targets_falkordb()
    ) or dialect in {"falkordb", "falkor"}
    fallback_labels = frozenset(node.target_model.class_labels)
    rel_type = (
        getattr(node.edge_model, "__type__", "") or node.edge_model.__name__.upper()
        if node.edge_model is not None
        else node.descriptor.rel_type
    )

    items_by_key: dict[object, list[Node]] = {key: [] for key in parents_by_key}
    pairs_by_key: dict[object, list[tuple[Node, Relationship]]] = (
        {key: [] for key in parents_by_key} if node.edge_model is not None else {}
    )
    next_parents: list[Node] = []
    seen_next_ids: set[int] = set()
    context = f"Cannot hydrate eager-loaded '{node.source_model.__name__}.{node.attr}'"

    for record in rows:
        if not isinstance(record, Mapping):
            raise VoyagerError(
                f"{context}: expected each row to be a mapping, got {type(record).__name__}.",
                code="SCHEMA_ERROR",
            )
        lowered = {str(k).lower(): k for k in record if isinstance(k, str)}
        src_col = (
            plan.source_key_alias
            if plan.source_key_alias in record
            else lowered.get(plan.source_key_alias.lower())
        )
        if src_col is None:
            available = ", ".join(sorted(str(k) for k in record)) or "<none>"
            raise VoyagerError(
                f"{context}: record has no '{plan.source_key_alias}' column "
                f"(available columns: {available}).",
                code="SCHEMA_ERROR",
            )
        raw_src_key = record[src_col]
        src_key_val = _decode_age_scalar(raw_src_key) if decode_scalars else raw_src_key
        if not isinstance(src_key_val, Hashable) or src_key_val not in items_by_key:
            continue

        element_id: str | None = None
        raw_id: int | str | None = None
        loaded_labels = fallback_labels
        has_loaded_labels = False

        if plan.supports_labels:
            eid_col = (
                plan.target_eid_alias
                if plan.target_eid_alias is not None and plan.target_eid_alias in record
                else (
                    lowered.get(plan.target_eid_alias.lower())
                    if plan.target_eid_alias is not None
                    else None
                )
            )
            labels_col = (
                plan.target_labels_alias
                if plan.target_labels_alias is not None and plan.target_labels_alias in record
                else (
                    lowered.get(plan.target_labels_alias.lower())
                    if plan.target_labels_alias is not None
                    else None
                )
            )
            element_id, raw_id = _decode_metadata_eid(
                record[eid_col] if eid_col is not None else None,
                is_falkordb=is_falkordb,
                is_age=is_age,
            )
            decoded_labels = (
                _decode_metadata_labels(record[labels_col]) if labels_col is not None else None
            )
            has_loaded_labels = decoded_labels is not None
            if decoded_labels is not None:
                loaded_labels = decoded_labels

        resolved_cls = session._resolve_target_node_class(
            loaded_labels,
            requested_model=node.target_model,
            has_loaded_labels=has_loaded_labels,
        )
        assert resolved_cls is not None

        target_cols = plan.model_column_map.get(resolved_cls)
        if target_cols is None:
            target_cols = tuple(
                (attr, prop, attr) for attr, prop in _projection_columns(resolved_cls)
            )
        strict_cols = resolved_cls is node.target_model
        raw_props: dict[str, object] = {}
        for attr, _prop_name, alias in target_cols:
            col_key = alias if alias in record else lowered.get(alias.lower())
            if col_key is None:
                if strict_cols or attr in plan.required_base_attrs:
                    available = ", ".join(sorted(str(k) for k in record)) or "<none>"
                    raise VoyagerError(
                        f"{context}: record has no '{alias}' column "
                        f"(available columns: {available}).",
                        code="SCHEMA_ERROR",
                    )
                continue
            val = record[col_key]
            raw_props[attr] = _decode_age_scalar(val) if decode_scalars else val

        if explicit_sql_nulls:
            properties = raw_props
        else:
            properties = {attr: val for attr, val in raw_props.items() if val is not None}

        graph_node = GraphNode(
            id=raw_id,
            element_id=element_id,
            labels=loaded_labels,
            properties=properties,
        )
        target_obj = session._hydrate_resolved_graph_node(
            graph_node,
            resolved_cls,
            has_loaded_labels=has_loaded_labels,
        )
        items_by_key[src_key_val].append(target_obj)

        obj_id = id(target_obj)
        if obj_id not in seen_next_ids:
            seen_next_ids.add(obj_id)
            next_parents.append(target_obj)

        if node.edge_model is not None:
            raw_edge: dict[str, object] = {}
            for attr, _prop_name, col_alias in plan.edge_columns:
                col_key = col_alias if col_alias in record else lowered.get(col_alias.lower())
                if col_key is None:
                    available = ", ".join(sorted(str(k) for k in record)) or "<none>"
                    raise VoyagerError(
                        f"{context}: record has no '{col_alias}' column "
                        f"(available columns: {available}).",
                        code="SCHEMA_ERROR",
                    )
                val = record[col_key]
                raw_edge[attr] = _decode_age_scalar(val) if decode_scalars else val
            if explicit_sql_nulls:
                edge_props = raw_edge
            else:
                edge_props = {attr: val for attr, val in raw_edge.items() if val is not None}

            rel_element_id: str | None = None
            rel_raw_id: int | str | None = None
            if plan.edge_eid_alias is not None:
                rel_eid_col = (
                    plan.edge_eid_alias
                    if plan.edge_eid_alias in record
                    else lowered.get(plan.edge_eid_alias.lower())
                )
                if rel_eid_col is not None:
                    rel_element_id, rel_raw_id = _decode_metadata_eid(
                        record[rel_eid_col],
                        is_falkordb=is_falkordb,
                        is_age=is_age,
                    )

            graph_rel = GraphRelationship(
                id=rel_raw_id,
                element_id=rel_element_id,
                type=rel_type,
                properties=edge_props,
            )
            hydrated_rel = session._hydrate_graph_relationship(
                graph_rel,
                explicit_model=node.edge_model,
            )
            pairs_by_key[src_key_val].append((target_obj, cast(Relationship, hydrated_rel)))

    if node.descriptor.cardinality == "one":
        for key, targets in items_by_key.items():
            if len(targets) > 1:
                raise VoyagerError(
                    f"Expected at most one target for relationship '{node.attr}' "
                    f"(cardinality='one'), found {len(targets)}.",
                    code="SCHEMA_ERROR",
                    context={"attribute": node.attr, "source_key": key, "count": len(targets)},
                )

    for key, parent_list in parents_by_key.items():
        targets = items_by_key[key]
        edges = pairs_by_key[key] if node.edge_model is not None else None
        for parent in parent_list:
            parent._set_loaded(node.attr, targets, edges=edges)

    return next_parents


def _selectin_compile_dialect(session: _SessionBase) -> str | None:
    from voyager_ogm._voyager_rs import dialect_is_falkordb

    dialect = getattr(session, "dialect", None)
    if (
        isinstance(dialect, str)
        and not dialect_is_falkordb(dialect)
        and session._compiles_as_cypher(dialect)
        and session._targets_falkordb()
    ):
        return "falkordb"
    return None


def execute_selectin_sync(
    session: Session,
    root_model: type[Node],
    parents: Sequence[Node],
    options: Sequence[LoadOption[Node, Node]],
) -> None:
    """Executes BFS batched ``selectinload`` queries synchronously."""
    if not parents or not options:
        return
    from voyager_ogm.session import _needs_product_probe_for_metadata

    roots = build_load_tree(root_model, options)
    adopt = getattr(session, "_adopt_known_server_product", None)
    if callable(adopt):
        adopt()
    if _needs_product_probe_for_metadata(session):
        session._probe_server_product_sync()
    compile_dialect = _selectin_compile_dialect(session)
    queue: list[tuple[_LoadTreeNode, Sequence[Node]]] = [(node, parents) for node in roots.values()]
    while queue:
        node, level_parents = queue.pop(0)
        if not level_parents:
            continue
        parents_by_key, batches = _collect_parent_batches(level_parents, node)
        if not batches:
            continue
        plan = _build_step_plan(session, node)
        all_rows: list[object] = []
        for batch_keys in batches:
            res = session._execute_sync_internal(
                plan.query,
                {"keys": batch_keys},
                keep_hidden_for_hydration=True,
                dialect_override=compile_dialect,
            )
            all_rows.extend(res.all())
        next_parents = _hydrate_step_rows(session, plan, all_rows, parents_by_key)
        if next_parents and node.children:
            for child in node.children.values():
                queue.append((child, next_parents))


async def execute_selectin_async(
    session: AsyncSession,
    root_model: type[Node],
    parents: Sequence[Node],
    options: Sequence[LoadOption[Node, Node]],
) -> None:
    """Executes BFS batched ``selectinload`` queries asynchronously."""
    if not parents or not options:
        return
    from voyager_ogm.session import _needs_product_probe_for_metadata

    roots = build_load_tree(root_model, options)
    adopt = getattr(session, "_adopt_known_server_product", None)
    if callable(adopt):
        adopt()
    if _needs_product_probe_for_metadata(session):
        await session._probe_server_product_async()
    compile_dialect = _selectin_compile_dialect(session)
    queue: list[tuple[_LoadTreeNode, Sequence[Node]]] = [(node, parents) for node in roots.values()]
    while queue:
        node, level_parents = queue.pop(0)
        if not level_parents:
            continue
        parents_by_key, batches = _collect_parent_batches(level_parents, node)
        if not batches:
            continue
        plan = _build_step_plan(session, node)
        all_rows: list[object] = []
        for batch_keys in batches:
            res = await session._execute_async_internal(
                plan.query,
                {"keys": batch_keys},
                keep_hidden_for_hydration=True,
                dialect_override=compile_dialect,
            )
            all_rows.extend(res.all())
        next_parents = _hydrate_step_rows(session, plan, all_rows, parents_by_key)
        if next_parents and node.children:
            for child in node.children.values():
                queue.append((child, next_parents))
