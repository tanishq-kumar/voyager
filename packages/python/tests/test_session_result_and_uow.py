"""Offline regression tests for Python session results, UoW, models and bridge errors.

Live coverage for the database-backed parts lives in
``test_live_session_uow_and_errors.py``.
"""

from __future__ import annotations

import asyncio
from typing import Any

import pyarrow as pa
import pytest
from voyager_ogm import AsyncSession, Session
from voyager_ogm.bridges.mock import (
    AsyncMockBridge,
    AsyncMockTransaction,
    MockBridge,
    MockTransaction,
)
from voyager_ogm.entities import GraphNode, GraphRelationship
from voyager_ogm.errors import (
    ERROR_CODES,
    AmbiguousModelError,
    FieldConstraintError,
    ReadOnlyViolation,
    SchemaValidationError,
    VoyagerError,
    VoyagerInputValueError,
    VoyagerTransactionError,
    _error_class_for_code,
    wrap_driver_error,
)
from voyager_ogm.ingestion import BulkIngestionPlan
from voyager_ogm.models import (
    Field,
    Mapped,
    Node,
    Relationship,
    RelationshipTo,
    relationship,
)
from voyager_ogm.types import Duration, Point


class ClearFriendPerson(Node):
    __label__ = "ZzSessionClearPerson"
    id: Mapped[str] = Field(primary_key=True)
    friends: RelationshipTo[ClearFriendPerson] = RelationshipTo(
        target="ClearFriendPerson", rel_type="ZZ_SESSION_CLEAR"
    )


class RetryConnectionPerson(Node):
    __label__ = "ZzFlushRetryOfflinePerson"
    id: Mapped[str] = Field(primary_key=True)
    one: RelationshipTo[RetryConnectionPerson] = RelationshipTo(
        target="RetryConnectionPerson", rel_type="ZZ_FLUSH_RETRY_OFFLINE_ONE"
    )
    two: RelationshipTo[RetryConnectionPerson] = RelationshipTo(
        target="RetryConnectionPerson", rel_type="ZZ_FLUSH_RETRY_OFFLINE_TWO"
    )


class TypedValidationNode(Node):
    __label__ = "ZzTypedValidationNode"
    id: Mapped[str] = Field(primary_key=True)
    count: Mapped[int] = Field()
    flag: Mapped[bool] = Field()
    score: Mapped[float] = Field(ge=0.0, le=10.0)

    @property
    def label_text(self) -> str:
        return f"{self.id}:{self.count}"

    @label_text.setter
    def label_text(self, value: str) -> None:
        node_id, count = value.split(":")
        self.id = node_id
        self.count = int(count)


class SavepointStateNode(Node):
    __label__ = "ZzSavepointStateNode"
    id: Mapped[str] = Field(primary_key=True)
    value: Mapped[int] = Field(default=0)


@relationship(
    type_name="ZZ_SESSION_LABELLED_REL",
    source_node=TypedValidationNode,
    target_node=TypedValidationNode,
)
class LabelledRelationship(Relationship):
    edge_id: Mapped[str] = Field(primary_key=True)
    weight: Mapped[int] = Field(default=0)

    @property
    def edge_text(self) -> str:
        return f"{self.edge_id}:{self.weight}"

    @edge_text.setter
    def edge_text(self, value: str) -> None:
        edge_id, weight = value.split(":")
        self.edge_id = edge_id
        self.weight = int(weight)

    @property
    def read_only_label(self) -> str:
        return "fixed"


class _DriverError(Exception):
    pass


class _RaisingNextBatchStream:
    columns = ("v",)
    is_server_streaming = True
    is_closed = False

    def next_batch(self) -> Any:
        raise _DriverError("stream pull failed")

    def close(self) -> None:
        self.is_closed = True


class _RaisingAsyncNextBatchStream(_RaisingNextBatchStream):
    async def next_batch(self) -> Any:
        raise _DriverError("stream pull failed")

    async def close(self) -> None:
        self.is_closed = True


class _FailingLifecycleTransaction(MockTransaction):
    def __init__(self, bridge: MockBridge, fail_method: str) -> None:
        super().__init__(bridge)
        self._fail_method = fail_method

    def _maybe_fail(self, method: str) -> None:
        if self._fail_method == method:
            raise _DriverError(f"{method} failed")

    def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        if self._fail_method == "next_batch":
            return _RaisingNextBatchStream()
        return super().stream(statement, parameters, fetch_size)

    def commit(self) -> None:
        self._maybe_fail("commit")
        super().commit()

    def rollback(self) -> None:
        self._maybe_fail("rollback")
        super().rollback()

    def savepoint(self, name: str) -> None:
        self._maybe_fail("savepoint")
        super().savepoint(name)

    def rollback_to_savepoint(self, name: str) -> None:
        self._maybe_fail("rollback_to_savepoint")
        super().rollback_to_savepoint(name)

    def release_savepoint(self, name: str) -> None:
        self._maybe_fail("release_savepoint")
        super().release_savepoint(name)


class _FailingLifecycleBridge(MockBridge):
    def __init__(self, fail_method: str) -> None:
        super().__init__()
        self._fail_method = fail_method

    def begin_transaction(self) -> Any:
        if self._fail_method == "begin":
            raise _DriverError("begin failed")
        return _FailingLifecycleTransaction(self, self._fail_method)

    def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        if self._fail_method == "next_batch":
            return _RaisingNextBatchStream()
        return super().stream(statement, parameters, fetch_size)


class _AsyncFailingLifecycleTransaction(AsyncMockTransaction):
    def __init__(self, transaction: MockTransaction, fail_method: str) -> None:
        super().__init__(transaction)
        self._fail_method = fail_method

    def _maybe_fail(self, method: str) -> None:
        if self._fail_method == method:
            raise _DriverError(f"{method} failed")

    async def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        if self._fail_method == "next_batch":
            return _RaisingAsyncNextBatchStream()
        return await super().stream(statement, parameters, fetch_size)

    async def commit(self) -> None:
        self._maybe_fail("commit")
        await super().commit()

    async def rollback(self) -> None:
        self._maybe_fail("rollback")
        await super().rollback()

    async def savepoint(self, name: str) -> None:
        self._maybe_fail("savepoint")
        await super().savepoint(name)

    async def rollback_to_savepoint(self, name: str) -> None:
        self._maybe_fail("rollback_to_savepoint")
        await super().rollback_to_savepoint(name)

    async def release_savepoint(self, name: str) -> None:
        self._maybe_fail("release_savepoint")
        await super().release_savepoint(name)


class _AsyncFailingLifecycleBridge(AsyncMockBridge):
    def __init__(self, fail_method: str) -> None:
        super().__init__()
        self._fail_method = fail_method

    async def begin_transaction(self) -> Any:
        if self._fail_method == "begin":
            raise _DriverError("begin failed")
        return _AsyncFailingLifecycleTransaction(MockTransaction(self.sync_mock), self._fail_method)

    async def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        if self._fail_method == "next_batch":
            return _RaisingAsyncNextBatchStream()
        return await super().stream(statement, parameters, fetch_size)


class InFailedSqlTransactionError(Exception):
    pass


InFailedSqlTransactionError.__name__ = "InFailedSqlTransaction"


# --- to_arrow_reader sync/async and native/bridge parity ---


@pytest.mark.asyncio
async def test_async_to_arrow_reader_probes_null_first_batch() -> None:
    bridge = AsyncMockBridge()
    bridge.queue_result([{"v": None}, {"v": None}, {"v": 3}, {"v": 4}])
    async with AsyncSession(bridge=bridge, dialect="cypher") as session:
        async with session.stream(
            "UNWIND [null, null, 3, 4] AS v RETURN v", fetch_size=2
        ) as stream:
            reader = await stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            assert reader.read_all().to_pydict() == {"v": [None, None, 3, 4]}


@pytest.mark.asyncio
async def test_async_to_arrow_reader_rejects_incompatible_drift() -> None:
    bridge = AsyncMockBridge()
    bridge.queue_result([{"v": i} for i in range(1, 8)] + [{"v": "8"}, {"v": "9"}])
    async with AsyncSession(bridge=bridge, dialect="cypher") as session:
        async with session.stream("UNWIND range(1, 9) AS v RETURN v", fetch_size=7) as stream:
            reader = await stream.to_arrow_reader()
            assert reader.schema == pa.schema([pa.field("v", pa.int64(), nullable=True)])
            with pytest.raises(ValueError, match="SchemaDriftError on column 'v'"):
                reader.read_all()


# --- async flush retry leaves only unexecuted groups pending ---


@pytest.mark.asyncio
async def test_async_flush_retry_does_not_repeat_committed_relationship() -> None:
    bridge = AsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice = RetryConnectionPerson(id="zz_flush_retry_a")
    bob = RetryConnectionPerson(id="zz_flush_retry_b")
    carol = RetryConnectionPerson(id="zz_flush_retry_c")
    for person in (alice, bob, carol):
        session.register(person, is_clean=True)

    attempts = {"two": 0}

    def before(statement: str, _params: dict[str, object]) -> None:
        if "ZZ_FLUSH_RETRY_OFFLINE_TWO" in statement:
            attempts["two"] += 1
            if attempts["two"] == 1:
                raise RuntimeError("injected failure on second relationship group")

    session.add_hook(before_execute=before)
    alice.one.connect(bob)
    alice.two.connect(carol)
    with pytest.raises(RuntimeError, match="injected failure"):
        await session.flush()
    assert len(session._pending_relationships) == 1

    await session.flush()
    assert session._pending_relationships == []
    statements = [statement for statement, _ in bridge.executed_queries]
    assert sum("ZZ_FLUSH_RETRY_OFFLINE_ONE" in statement for statement in statements) == 1
    assert sum("ZZ_FLUSH_RETRY_OFFLINE_TWO" in statement for statement in statements) == 1


# --- Session.clear() drops staged relationship writes ---


def test_session_clear_drops_staged_relationship_operations() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)
    alice = ClearFriendPerson(id="zz_session_clear_a")
    bob = ClearFriendPerson(id="zz_session_clear_b")
    session.register(alice, is_clean=True)
    session.register(bob, is_clean=True)

    alice.friends.connect(bob)
    assert len(session._pending_relationships) == 1
    session.clear()
    assert session._pending_relationships == []

    session.flush()
    assert not any("ZZ_SESSION_CLEAR" in statement for statement, _ in bridge.executed_queries)


# --- descriptors, validators and primary-key immutability ---


def test_node_setattr_routes_property_setter() -> None:
    node = TypedValidationNode(id="n1", count=1, flag=True, score=5.0)
    node.label_text = "n2:7"
    assert node.id == "n2"
    assert node.count == 7
    assert "label_text" not in node._values
    assert "label_text" not in node._dirty_fields


def test_relationship_setattr_routes_property_setter() -> None:
    rel = LabelledRelationship(edge_id="e1", weight=1)
    rel.edge_text = "e2:5"
    assert rel.edge_id == "e2"
    assert rel.weight == 5
    assert "edge_text" not in rel._values
    assert "edge_text" not in rel._dirty_fields
    with pytest.raises(AttributeError, match="no setter"):
        rel.read_only_label = "changed"


@pytest.mark.parametrize(
    ("field_kwargs", "constraint"),
    [
        ({"ge": 0.0}, "ge"),
        ({"gt": 0.0}, "gt"),
        ({"le": 10.0}, "le"),
        ({"lt": 10.0}, "lt"),
    ],
)
def test_nan_is_rejected_by_numeric_bounds(field_kwargs: dict[str, float], constraint: str) -> None:
    class NanBound(Node):
        __label__ = "ZzNanBound"
        id: Mapped[str] = Field(primary_key=True)
        value: Mapped[float] = Field(**field_kwargs)

    with pytest.raises(FieldConstraintError) as exc:
        NanBound(id="n", value=float("nan"))
    assert exc.value.constraint == constraint

    valid = NanBound(id="n", value=1.0)
    with pytest.raises(FieldConstraintError):
        valid.value = float("nan")


def test_bool_is_rejected_for_integer_and_float_fields() -> None:
    with pytest.raises(SchemaValidationError):
        TypedValidationNode(id="n1", count=True, flag=False, score=1.0)
    with pytest.raises(SchemaValidationError):
        TypedValidationNode(id="n1", count=1, flag=False, score=True)

    node = TypedValidationNode(id="n1", count=1, flag=True, score=1.0)
    with pytest.raises(SchemaValidationError):
        node.count = False
    with pytest.raises(SchemaValidationError):
        node.score = True
    assert node.count == 1
    assert node.score == 1.0


def test_loaded_primary_key_cannot_be_changed() -> None:
    node = TypedValidationNode.from_graph_node(
        GraphNode(
            id="1",
            labels=frozenset({"ZzTypedValidationNode"}),
            properties={"id": "orig", "count": 1, "flag": True, "score": 1.0},
        )
    )
    with pytest.raises(SchemaValidationError):
        node.id = "changed"
    assert node.id == "orig"

    fresh = TypedValidationNode(id="new", count=1, flag=True, score=1.0)
    fresh.id = "renamed"
    assert fresh.id == "renamed"


def test_loaded_relationship_primary_key_cannot_be_changed() -> None:
    rel = LabelledRelationship.from_graph_relationship(
        GraphRelationship(
            id=1,
            element_id="5:1:1",
            type="ZZ_SESSION_LABELLED_REL",
            properties={"edge_id": "orig", "weight": 1},
        )
    )
    with pytest.raises(SchemaValidationError):
        rel.edge_id = "changed"
    assert rel.edge_id == "orig"

    fresh = LabelledRelationship(edge_id="new", weight=1)
    fresh.edge_id = "renamed"
    assert fresh.edge_id == "renamed"


# --- UoW rollback_to_savepoint ordered savepoint stack ---


def test_uow_rollback_to_savepoint_discards_later_snapshots() -> None:
    session = Session(enable_identity_map=True)
    uow = session.unit_of_work()
    uow.create_savepoint("sp1")
    uow.create_savepoint("sp2")
    uow.create_savepoint("sp3")
    uow.rollback_to_savepoint("sp1")
    assert [entry.name for entry in uow._savepoints] == ["sp1"]
    assert "sp1" in uow._snapshots
    assert "sp2" not in uow._snapshots
    assert "sp3" not in uow._snapshots
    assert "sp2" not in uow._relationship_snapshots
    assert "sp3" not in uow._relationship_snapshots


def test_session_uow_rollback_to_savepoint_discards_later_snapshots() -> None:
    session = Session(enable_identity_map=True)
    node = ClearFriendPerson(id="zz_session_uow")
    session.register(node, is_clean=True)
    uow = session.unit_of_work()
    uow.create_savepoint("outer")
    node.id = "zz_session_uow_changed"
    uow.create_savepoint("inner")
    uow.rollback_to_savepoint("outer")
    assert "inner" not in uow._snapshots
    assert "inner" not in uow._relationship_snapshots
    assert node.id == "zz_session_uow"


def test_uow_shadowed_savepoint_rollback_matches_native_stack() -> None:
    session = Session(enable_identity_map=True)
    node = SavepointStateNode(id="zz_shadow_savepoint", value=0)
    session.register(node, is_clean=True)
    uow = session.unit_of_work()
    uow.create_savepoint("sp1")
    node.value = 1
    uow.create_savepoint("sp2")
    node.value = 2
    uow.create_savepoint("sp1")
    node.value = 3
    uow.rollback_to_savepoint("sp2")
    assert node.value == 1
    assert [entry.name for entry in uow._savepoints] == ["sp1", "sp2"]
    uow.rollback_to_savepoint("sp1")
    assert node.value == 0
    assert [entry.name for entry in uow._savepoints] == ["sp1"]


def test_uow_release_shadowed_savepoint_keeps_earlier_occurrence() -> None:
    session = Session(enable_identity_map=True)
    node = SavepointStateNode(id="zz_shadow_release", value=0)
    session.register(node, is_clean=True)
    uow = session.unit_of_work()
    uow.create_savepoint("sp1")
    node.value = 1
    uow.create_savepoint("sp2")
    node.value = 2
    uow.create_savepoint("sp1")
    node.value = 3
    uow.release_savepoint("sp1")
    assert [entry.name for entry in uow._savepoints] == ["sp1", "sp2"]
    uow.rollback_to_savepoint("sp2")
    assert node.value == 1
    uow.rollback_to_savepoint("sp1")
    assert node.value == 0


# --- result exports and iter_batches order ---


@pytest.mark.parametrize(
    "export_order",
    [
        (),
        ("arrow",),
        ("polars",),
        ("arrow", "polars"),
        ("polars", "arrow"),
        ("arrow", "arrow"),
    ],
)
def test_iter_batches_preserves_records_and_arrow_metadata_after_exports(
    export_order: tuple[str, ...],
) -> None:
    row = {
        "a": GraphNode(id=1, element_id="4:1:1", labels={"ZzExportNode"}, properties={"name": "A"}),
        "r": GraphRelationship(
            id=2,
            element_id="5:1:2",
            type="ZZ_EXPORT_REL",
            start_id=1,
            end_id=2,
            properties={"w": 1},
        ),
        "pt": Point(latitude=1.0, longitude=2.0),
        "dur": Duration(days=1),
    }
    bridge = MockBridge()
    bridge.queue_result([row, row])
    with Session(bridge=bridge, dialect="cypher") as session:
        result = session.execute("RETURN 1")
        for export in export_order:
            getattr(result, f"to_{export}")()

        expected = result.all()
        dict_rows = [
            record
            for batch in result.iter_batches(batch_size=1, as_format="dicts")
            for record in batch
        ]
        assert dict_rows == expected
        assert isinstance(dict_rows[0]["a"], GraphNode)
        assert isinstance(dict_rows[0]["r"], GraphRelationship)
        assert isinstance(dict_rows[0]["pt"], Point)
        assert isinstance(dict_rows[0]["dur"], Duration)

        arrow_batches = list(result.iter_batches(batch_size=1, as_format="arrow"))
        assert len(arrow_batches) == 2
        schema = arrow_batches[0].schema
        assert schema.field("a").metadata[b"voyager.kind"] == b"node"
        assert schema.field("r").metadata[b"voyager.kind"] == b"relationship"
        assert schema.field("pt").metadata[b"voyager.type"] == b"point"
        assert schema.field("dur").metadata[b"voyager.type"] == b"duration"

        polars_batches = list(result.iter_batches(batch_size=1, as_format="polars"))
        assert sum(batch.height for batch in polars_batches) == 2


# --- error-code subclass mapping shared by native and bridge ---


_SPECIAL_ERROR_CLASSES: dict[str, type[VoyagerError]] = {
    "TRANSACTION_ERROR": VoyagerTransactionError,
    "READ_ONLY_VIOLATION": ReadOnlyViolation,
    "INVALID_SCHEMA": SchemaValidationError,
    "SCHEMA_VALIDATION_ERROR": SchemaValidationError,
    "AMBIGUOUS_MODEL": AmbiguousModelError,
    "INVALID_INPUT": VoyagerInputValueError,
}


@pytest.mark.parametrize("code", sorted(ERROR_CODES))
def test_wrap_driver_error_maps_every_error_code_to_expected_subclass(code: str) -> None:
    expected = _SPECIAL_ERROR_CLASSES.get(code, VoyagerError)
    assert _error_class_for_code(code) is expected
    wrapped = wrap_driver_error(_DriverError("database exploded"), code=code)
    assert type(wrapped) is expected
    assert wrapped.code == code


# --- bridge error wrapping across every lifecycle and stream path ---


def test_backend_bridge_wraps_database_errors_without_losing_voyager_error() -> None:
    class _RaisingBridge(MockBridge):
        def execute(self, statement: str, parameters: dict[str, object] | None = None):
            del statement, parameters
            raise _DriverError("database exploded")

    session = Session(bridge=_RaisingBridge(), dialect="cypher", backend="bridge")
    try:
        with pytest.raises(VoyagerError) as exc:
            session.execute("RETURN 1")
        assert isinstance(exc.value.__cause__, _DriverError)
    finally:
        session.close()


def test_backend_bridge_transaction_error_uses_voyager_transaction_error() -> None:
    class _AbortedTransaction(MockTransaction):
        def execute(
            self, statement: str, parameters: dict[str, Any] | None = None
        ) -> list[dict[str, Any]]:
            raise InFailedSqlTransactionError("current transaction is aborted")

    class _AbortedBridge(MockBridge):
        def begin_transaction(self) -> Any:
            return _AbortedTransaction(self)

    session = Session(bridge=_AbortedBridge(), dialect="cypher", backend="bridge")
    try:
        tx = session.transaction()
        try:
            with pytest.raises(VoyagerTransactionError) as exc:
                tx.execute("RETURN 1")
            assert exc.value.code == "TRANSACTION_ERROR"
            assert isinstance(exc.value, VoyagerError)
        finally:
            tx.rollback()
    finally:
        session.close()


@pytest.mark.parametrize(
    "fail_method",
    [
        "begin",
        "commit",
        "rollback",
        "savepoint",
        "rollback_to_savepoint",
        "release_savepoint",
    ],
)
def test_bridge_transaction_lifecycle_errors_are_wrapped(fail_method: str) -> None:
    bridge = _FailingLifecycleBridge(fail_method)
    session = Session(bridge=bridge, dialect="cypher", backend="bridge")
    try:
        if fail_method == "begin":
            with pytest.raises(VoyagerError) as exc:
                session.transaction()
            assert isinstance(exc.value.__cause__, _DriverError)
            return
        tx = session.transaction()
        try:
            with pytest.raises(VoyagerError) as exc:
                if fail_method == "commit":
                    tx.commit()
                elif fail_method == "rollback":
                    tx.rollback()
                elif fail_method == "savepoint":
                    tx.create_savepoint("sp")
                elif fail_method == "rollback_to_savepoint":
                    tx.rollback_to_savepoint("sp")
                else:
                    tx.release_savepoint("sp")
            assert isinstance(exc.value.__cause__, _DriverError)
        finally:
            if tx.is_active:
                try:
                    tx.rollback()
                except Exception:
                    pass
    finally:
        session.close()


def test_bridge_session_stream_pull_errors_are_wrapped() -> None:
    session = Session(
        bridge=_FailingLifecycleBridge("next_batch"), dialect="cypher", backend="bridge"
    )
    try:
        with session.stream("RETURN 1", fetch_size=1) as stream:
            with pytest.raises(VoyagerError) as exc:
                next(stream)
            assert isinstance(exc.value.__cause__, _DriverError)
    finally:
        session.close()


def test_bridge_transaction_stream_pull_errors_are_wrapped() -> None:
    session = Session(
        bridge=_FailingLifecycleBridge("next_batch"), dialect="cypher", backend="bridge"
    )
    try:
        tx = session.transaction()
        try:
            with tx.stream("RETURN 1", fetch_size=1) as stream:
                with pytest.raises(VoyagerError) as exc:
                    next(stream)
                assert isinstance(exc.value.__cause__, _DriverError)
        finally:
            if tx.is_active:
                tx.rollback()
    finally:
        session.close()


def test_async_bridge_transaction_lifecycle_and_stream_errors_are_wrapped() -> None:
    async def run() -> None:
        for fail_method in (
            "begin",
            "commit",
            "rollback",
            "savepoint",
            "rollback_to_savepoint",
            "release_savepoint",
            "next_batch",
        ):
            bridge = _AsyncFailingLifecycleBridge(fail_method)
            session = AsyncSession(bridge=bridge, dialect="cypher", backend="bridge")
            try:
                if fail_method == "begin":
                    with pytest.raises(VoyagerError) as exc:
                        await session.transaction().begin()
                    assert isinstance(exc.value.__cause__, _DriverError)
                    continue
                if fail_method == "next_batch":
                    async with session.stream("RETURN 1", fetch_size=1) as stream:
                        with pytest.raises(VoyagerError) as exc:
                            await stream.__anext__()
                        assert isinstance(exc.value.__cause__, _DriverError)
                    continue
                tx = session.transaction()
                await tx.begin()
                try:
                    with pytest.raises(VoyagerError) as exc:
                        if fail_method == "commit":
                            await tx.commit()
                        elif fail_method == "rollback":
                            await tx.rollback()
                        elif fail_method == "savepoint":
                            await tx.create_savepoint("sp")
                        elif fail_method == "rollback_to_savepoint":
                            await tx.rollback_to_savepoint("sp")
                        else:
                            await tx.release_savepoint("sp")
                    assert isinstance(exc.value.__cause__, _DriverError)
                finally:
                    if tx.is_active:
                        try:
                            await tx.rollback()
                        except Exception:
                            pass
            finally:
                await session.close()

    asyncio.run(run())


def test_async_bridge_transaction_stream_pull_errors_are_wrapped() -> None:
    async def run() -> None:
        session = AsyncSession(
            bridge=_AsyncFailingLifecycleBridge("next_batch"),
            dialect="cypher",
            backend="bridge",
        )
        try:
            tx = session.transaction()
            await tx.begin()
            try:
                stream = tx.stream("RETURN 1", fetch_size=1)
                with pytest.raises(VoyagerError) as exc:
                    await stream.__anext__()
                assert isinstance(exc.value.__cause__, _DriverError)
                await stream.close()
            finally:
                if tx.is_active:
                    await tx.rollback()
        finally:
            await session.close()

    asyncio.run(run())


class _RaisingAsyncBridge(AsyncMockBridge):
    async def execute(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> list[dict[str, Any]]:
        del statement, parameters
        raise _DriverError("database exploded")

    async def stream(
        self,
        statement: str,
        parameters: dict[str, Any] | None = None,
        fetch_size: int = 1_000,
    ) -> Any:
        del statement, parameters, fetch_size
        raise _DriverError("stream open failed")

    async def execute_to_polars(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> Any:
        del statement, parameters
        raise _DriverError("polars export failed")

    async def execute_to_arrow(
        self, statement: str, parameters: dict[str, Any] | None = None
    ) -> Any:
        del statement, parameters
        raise _DriverError("arrow export failed")

    async def execute_bulk(self, plan_or_statement: Any, batches: Any = None) -> Any:
        del plan_or_statement, batches
        raise _DriverError("bulk execution failed")


def test_async_bridge_error_paths_include_statement_context() -> None:
    async def run() -> None:
        session = AsyncSession(bridge=_RaisingAsyncBridge(), dialect="cypher", backend="bridge")
        try:
            statements = {
                "execute": "MATCH (n) RETURN n",
                "execute_to_polars": "MATCH (n) RETURN n AS n",
                "execute_to_arrow": "MATCH (n) RETURN n AS node",
                "stream": "MATCH (n) RETURN n.name",
                "run_bulk": "UNWIND $batch AS row CREATE (:BulkItem)",
            }

            async def consume_stream() -> None:
                stream = session.stream(statements["stream"], fetch_size=1)
                await stream.open()

            plan = BulkIngestionPlan(
                statement=statements["run_bulk"],
                total_records=1,
                batch_size=1,
                dialect="cypher",
                batches_data=[[{"id": 1}]],
            )
            calls = {
                "execute": lambda: session.execute(statements["execute"]),
                "execute_to_polars": lambda: session.execute_to_polars(
                    statements["execute_to_polars"]
                ),
                "execute_to_arrow": lambda: session.execute_to_arrow(
                    statements["execute_to_arrow"]
                ),
                "stream": consume_stream,
                "run_bulk": lambda: session.run_bulk(plan),
            }
            for name, call in calls.items():
                with pytest.raises(VoyagerError) as exc:
                    await call()
                assert exc.value.statement == statements[name], name
                assert isinstance(exc.value.__cause__, _DriverError)
        finally:
            await session.close()

    asyncio.run(run())
