"""Voyager OGM in-memory Unit of Work and savepoint context managers.

The unit of work tracks in-memory entity state and uses the native Rust scope for
lifecycle transitions and savepoint bookkeeping. When bound to a session, it also
snapshots the identity map, explicit flush registrations and staged relationships
so rollback restores entity property values and pending writes.
"""

from __future__ import annotations

import copy
import itertools
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

from voyager_ogm._voyager_rs import NativeUnitOfWorkScope

if TYPE_CHECKING:
    from types import TracebackType

_unit_of_work_counter = itertools.count(1)
_UNSET = object()


@dataclass
class _EntitySnapshot:
    """Captured in-memory state of one entity tracked by a unit of work.

    ``node_identity_key``, ``pk_index_key``, ``rel_identity_key``, and
    ``registry_key`` record where the entity was tracked before the snapshot was
    taken. Restoring a snapshot reinstates exactly those lookups, so an entity
    registered inside a transaction is not left behind after a rollback.
    """

    entity: Any
    values: dict[str, Any] | None
    dirty_fields: dict[str, Any] | None
    node_identity_key: tuple[object, ...] | None = None
    pk_index_key: tuple[object, ...] | None = None
    rel_identity_key: tuple[object, ...] | None = None
    registry_key: tuple[object, ...] | None = None
    element_id: Any = _UNSET
    raw_id: Any = _UNSET
    loaded_labels: Any = _UNSET
    loaded_relationships: object = _UNSET


_Snapshot = dict[int, _EntitySnapshot]


@dataclass
class _SavepointSnapshot:
    """One ordered savepoint occurrence and its in-memory snapshots."""

    name: str
    snapshot: _Snapshot
    relationship_snapshot: list[Any]


def _key_for_value(mapping: Any, entity: Any) -> tuple[object, ...] | None:
    """Returns the mapping key that currently holds ``entity`` by identity."""
    for key, candidate in list(mapping.items()):
        if candidate is entity:
            return key
    return None


def _copy_mapping(values: dict[str, Any]) -> dict[str, Any]:
    """Returns a defensive copy of an entity property mapping.

    Deep copies preserve nested mutable values across a rollback. Values that
    cannot be deep-copied fall back to a shallow copy rather than failing.
    """
    try:
        return copy.deepcopy(values)
    except Exception:
        return dict(values)


class SavepointContext:
    """Context manager for a nested unit-of-work savepoint.

    Automatically releases the savepoint on successful block exit,
    or rolls back in-memory entities to the savepoint if an exception occurs.

    Attributes:
        name: Name of the savepoint.
        tx: Parent UnitOfWork instance.

    Example:
        >>> with uow.savepoint("sp1"):
        ...     pass  # changes here are isolated to sp1
    """

    def __init__(self, tx: UnitOfWork, name: str) -> None:
        """Initializes a SavepointContext.

        Args:
            tx: Parent unit of work.
            name: Savepoint name.
        """
        self.tx = tx
        self.name = name

    def __enter__(self) -> SavepointContext:
        """Creates the named savepoint."""
        self.tx.create_savepoint(self.name)
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Releases the savepoint on success or rolls back on exception."""
        if exc_type is not None:
            self.tx.rollback_to_savepoint(self.name)
            return
        self.tx.release_savepoint(self.name)


class UnitOfWork:
    """In-memory Unit of Work with savepoints and identity-map snapshots.

    Can be used explicitly or as a Python context manager (`with UnitOfWork() as uow:`).
    Use `Session.unit_of_work()` / `AsyncSession.unit_of_work()` to bind a unit of work
    to a session so rollback restores its tracked entities.

    Attributes:
        id: Unique unit-of-work scope ID.
        state: Current state string ('ACTIVE', 'COMMITTED', 'ROLLED_BACK').
        is_active: Boolean indicating if the unit of work is open.

    Example:
        >>> with session.unit_of_work() as uow:
        ...     # perform mutations
        ...     pass  # automatically committed on exit
    """

    def __init__(self, tx_id: int | None = None, session: Any = None) -> None:
        """Initializes a new UnitOfWork.

        Args:
            tx_id: Optional explicit unit-of-work scope ID integer.
            session: Optional Session or AsyncSession whose identity map is snapshotted.
        """
        resolved_id = tx_id if tx_id is not None else next(_unit_of_work_counter)
        self._native = NativeUnitOfWorkScope(resolved_id)
        self._session = session
        self._savepoints: list[_SavepointSnapshot] = []
        self._snapshots: dict[str, _Snapshot] = {}
        self._relationship_snapshots: dict[str, list[Any]] = {}
        self._initial_snapshot: _Snapshot | None = (
            self._capture_snapshot() if session is not None else None
        )
        self._initial_relationships: list[Any] | None = (
            session._pending_relationship_snapshot() if session is not None else None
        )

    @property
    def id(self) -> int:
        """Returns the unique unit-of-work scope identifier."""
        return self._native.id

    @property
    def state(self) -> str:
        """Returns the lifecycle state ('ACTIVE', 'COMMITTED', 'ROLLED_BACK')."""
        return self._native.state

    @property
    def is_active(self) -> bool:
        """Checks if the unit of work is actively accepting operations."""
        return self._native.is_active

    def savepoint(self, name: str) -> SavepointContext:
        """Creates a nested savepoint context manager.

        Args:
            name: Unique savepoint name.

        Returns:
            SavepointContext for use with `with uow.savepoint("name"):`.

        Raises:
            ValueError: If the unit of work is not active.
        """
        if not self.is_active:
            raise ValueError("Cannot create savepoint on inactive transaction")
        return SavepointContext(self, name)

    def create_savepoint(self, name: str) -> None:
        """Explicitly creates a savepoint in the active unit of work.

        Args:
            name: Unique savepoint name string.

        Raises:
            ValueError: If the unit of work is not active.
        """
        self._native.savepoint(name)
        if self._session is not None:
            self._savepoints.append(
                _SavepointSnapshot(
                    name=name,
                    snapshot=self._capture_snapshot(),
                    relationship_snapshot=self._session._pending_relationship_snapshot(),
                )
            )
            self._sync_snapshot_views()

    def rollback_to_savepoint(self, name: str) -> None:
        """Rolls back the active unit of work state to a named savepoint.

        Args:
            name: Savepoint name string.

        Raises:
            ValueError: If the savepoint does not exist or the unit of work is inactive.
        """
        self._native.rollback_to_savepoint(name)
        if self._session is not None:
            pos = self._last_savepoint_index(name)
            if pos is not None:
                entry = self._savepoints[pos]
                self._restore_snapshot(entry.snapshot)
                self._session._restore_pending_relationships(entry.relationship_snapshot)
                del self._savepoints[pos + 1 :]
                self._sync_snapshot_views()

    def _last_savepoint_index(self, name: str) -> int | None:
        """Returns the most recent ordered savepoint occurrence for ``name``."""
        for index in range(len(self._savepoints) - 1, -1, -1):
            if self._savepoints[index].name == name:
                return index
        return None

    def _sync_snapshot_views(self) -> None:
        """Mirrors the ordered savepoint stack into the name-keyed snapshot views."""
        self._snapshots.clear()
        self._relationship_snapshots.clear()
        for entry in self._savepoints:
            self._snapshots[entry.name] = entry.snapshot
            self._relationship_snapshots[entry.name] = entry.relationship_snapshot

    def release_savepoint(self, name: str) -> None:
        """Releases a named savepoint from the unit of work.

        Args:
            name: Savepoint name string.

        Raises:
            ValueError: If the savepoint does not exist or the unit of work is inactive.
        """
        self._native.release_savepoint(name)
        if self._session is not None:
            pos = self._last_savepoint_index(name)
            if pos is not None:
                self._savepoints.pop(pos)
                self._sync_snapshot_views()

    def commit(self) -> None:
        """Commits the unit of work, keeping entity state pending for `session.flush()`.

        Raises:
            ValueError: If the unit of work is not active.
        """
        self._native.commit()
        self._savepoints.clear()
        self._snapshots.clear()
        self._relationship_snapshots.clear()
        self._initial_snapshot = None
        self._initial_relationships = None

    def rollback(self) -> None:
        """Rolls back the unit of work and restores the session's in-memory entities.

        Raises:
            ValueError: If the unit of work is not active.
        """
        self._native.rollback()
        if self._initial_snapshot is not None:
            self._restore_snapshot(self._initial_snapshot)
        if self._initial_relationships is not None and self._session is not None:
            self._session._restore_pending_relationships(self._initial_relationships)
        self._savepoints.clear()
        self._snapshots.clear()
        self._relationship_snapshots.clear()
        self._initial_snapshot = None
        self._initial_relationships = None

    def __enter__(self) -> UnitOfWork:
        """Enters the unit-of-work context."""
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Commits on clean exit, or rolls back if an exception occurred."""
        if exc_type is not None:
            if self.is_active:
                self.rollback()
            return
        if self.is_active:
            self.commit()

    def track_entity(self, entity: Any) -> None:
        """Adds an entity to the rollback snapshot just before a write clears its state.

        A transaction snapshots its identity map, flush registry and pending
        relationships when it begins. Entities outside both registries (for
        example an Active Record instance saved inside the transaction without
        the identity map) are captured here, before ``save()`` or ``flush()``
        clears their dirty fields. Existing snapshots are never overwritten, so
        an entity tracked when the transaction began keeps its pre-transaction
        state.
        """
        if self._session is None:
            return
        if self._initial_snapshot is not None and id(entity) not in self._initial_snapshot:
            self._initial_snapshot[id(entity)] = self._capture_entity(
                entity, include_loaded_relationships=False
            )
        for entry in self._savepoints:
            if id(entity) not in entry.snapshot:
                entry.snapshot[id(entity)] = self._capture_entity(
                    entity, include_loaded_relationships=False
                )

    def _capture_entity(
        self, entity: Any, *, include_loaded_relationships: bool = True
    ) -> _EntitySnapshot:
        """Captures one entity's current property values, dirty fields and lookups."""
        values = getattr(entity, "_values", None)
        dirty_fields = getattr(entity, "_dirty_fields", None)
        loaded_relationships = (
            getattr(entity, "_loaded_relationships", None) if include_loaded_relationships else None
        )
        return _EntitySnapshot(
            entity=entity,
            values=_copy_mapping(values) if isinstance(values, dict) else None,
            dirty_fields=(_copy_mapping(dirty_fields) if isinstance(dirty_fields, dict) else None),
            node_identity_key=_key_for_value(self._session._node_identity_map, entity),
            pk_index_key=_key_for_value(self._session._node_pk_index, entity),
            rel_identity_key=_key_for_value(self._session._rel_identity_map, entity),
            registry_key=_key_for_value(self._session._flush_registrations, entity),
            element_id=getattr(entity, "_element_id", _UNSET),
            raw_id=getattr(entity, "_raw_id", _UNSET),
            loaded_labels=getattr(entity, "_loaded_labels", _UNSET),
            loaded_relationships=(
                dict(loaded_relationships) if isinstance(loaded_relationships, dict) else _UNSET
            ),
        )

    def _capture_snapshot(self) -> _Snapshot:
        """Captures session entities, their dirty fields and their lookups."""
        snapshot: _Snapshot = {}
        for entity in list(self._session._node_identity_map.values()):
            snapshot[id(entity)] = self._capture_entity(entity)
        for entity in list(self._session._node_pk_index.values()):
            snapshot.setdefault(id(entity), self._capture_entity(entity))
        for entity in list(self._session._rel_identity_map.values()):
            snapshot.setdefault(id(entity), self._capture_entity(entity))
        for entity in list(self._session._flush_registrations.values()):
            snapshot.setdefault(id(entity), self._capture_entity(entity))
        return snapshot

    def _restore_snapshot(self, snapshot: _Snapshot) -> None:
        """Restores session entities, flush registrations and staged relationships."""
        node_map = self._session._node_identity_map
        pk_index = self._session._node_pk_index
        rel_map = self._session._rel_identity_map
        for source_map in (
            node_map.values(),
            pk_index.values(),
            self._session._dirty_nodes,
            self._session._flush_registrations.values(),
        ):
            for tracked in list(source_map):
                if id(tracked) not in snapshot:
                    cache = getattr(tracked, "_loaded_relationships", None)
                    if isinstance(cache, dict):
                        cache.clear()
        restored_nodes: dict[tuple[object, ...], Any] = {}
        restored_pk_index: dict[tuple[object, ...], Any] = {}
        restored_rels: dict[tuple[object, ...], Any] = {}
        restored_registrations: dict[tuple[object, ...], Any] = {}
        dirty_nodes: set[Any] = set()
        dirty_rels: set[Any] = set()

        for entity_snapshot in snapshot.values():
            entity = entity_snapshot.entity
            if entity_snapshot.values is not None:
                entity._values = _copy_mapping(entity_snapshot.values)
            if entity_snapshot.dirty_fields is not None:
                entity._dirty_fields = _copy_mapping(entity_snapshot.dirty_fields)
            if entity_snapshot.element_id is not _UNSET:
                entity._element_id = entity_snapshot.element_id
            if entity_snapshot.raw_id is not _UNSET:
                entity._raw_id = entity_snapshot.raw_id
            if entity_snapshot.loaded_labels is not _UNSET:
                entity._loaded_labels = entity_snapshot.loaded_labels
            if isinstance(entity_snapshot.loaded_relationships, dict):
                entity._loaded_relationships = dict(entity_snapshot.loaded_relationships)
            else:
                cache = getattr(entity, "_loaded_relationships", None)
                if isinstance(cache, dict):
                    cache.clear()
            if entity_snapshot.node_identity_key is not None:
                restored_nodes[entity_snapshot.node_identity_key] = entity
            if entity_snapshot.pk_index_key is not None:
                restored_pk_index[entity_snapshot.pk_index_key] = entity
            if entity_snapshot.rel_identity_key is not None:
                restored_rels[entity_snapshot.rel_identity_key] = entity
            if entity_snapshot.registry_key is not None:
                restored_registrations[entity_snapshot.registry_key] = entity
            if getattr(entity, "dirty_fields", None):
                if (
                    entity_snapshot.node_identity_key is not None
                    or entity_snapshot.pk_index_key is not None
                ):
                    dirty_nodes.add(entity)
                if entity_snapshot.rel_identity_key is not None:
                    dirty_rels.add(entity)
            attach_session = getattr(entity, "_attach_session", None)
            if attach_session is not None:
                attach_session(self._session)

        node_map.clear()
        for key, entity in restored_nodes.items():
            node_map[key] = entity
        pk_index.clear()
        for key, entity in restored_pk_index.items():
            pk_index[key] = entity
        rel_map.clear()
        for key, entity in restored_rels.items():
            rel_map[key] = entity
        self._session._dirty_nodes = dirty_nodes
        self._session._dirty_rels = dirty_rels
        self._session._flush_registrations = restored_registrations
