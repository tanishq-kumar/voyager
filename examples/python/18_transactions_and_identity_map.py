"""Voyager OGM: Real Transactions, In-Memory Unit of Work & The Identity Map.

Teaches:
    - Real database transactions with `session.transaction()` (BEGIN/COMMIT/ROLLBACK)
      on any supported engine, including embedded DuckDB/DuckPGQ and Relate
    - In-memory Unit of Work boundaries with `session.unit_of_work()`
    - Unit of Work states: ACTIVE, COMMITTED, ROLLED_BACK (in-memory entity state)
    - Rollback restoring identity-mapped entity values to the begin snapshot
    - Fine-grained recovery using nested savepoints (`uow.savepoint()`)
    - Default-on Identity Map: identity validation and `session.get()` lookup
    - Vectorized batch flush (`session.flush()`) for dirty entities

Prerequisites:
    - Engine: None (offline / in-memory using MockBridge)
    - Live transaction section: Neo4j on VOYAGER_HOST:7687, or NEO4J_HOST when set
      (default 127.0.0.1; skipped when unreachable)
    - Extras: `neo4j` for the live section

Run with:
    `uv run python examples/python/18_transactions_and_identity_map.py`

Identity map guarantees and non-guarantees

`Session` and `AsyncSession` enable the identity map by default (`enable_identity_map=True`); pass `enable_identity_map=False` or set `VOYAGER_IDENTITY_MAP=false` to disable it. The map is scoped to one session object, not to a transaction: it starts empty, is kept for the life of the session (unless cleared or evicted), is cleared by `session.clear()` and `session.close()`, and is restored to its pre-transaction/pre-unit-of-work snapshot on rollback.

**Guarantees**
- **Same object for mapped nodes and relationships**: with the map enabled, loading the same node or relationship through `session.query(Model)` (`.all()`, `.first()`, iteration), relationship navigation (`.all()`, `.first()`, `.one()`, `.filter()`, `.with_edges()`), `session.hydrate(...)`, `session.register(...)`, or `selectinload` within one session returns the exact same in-memory Python object with pending edits intact; `AsyncSession` has the same guarantees. `session.get(Model, pk)` is a zero-I/O lookup in the same map and returns that object (or `None` when absent or disabled); it never queries the database.
- **Identity keys per engine**: node identity is the engine element identity on Neo4j, Memgraph, Apache AGE, and Relate. On FalkorDB, nodes with a declared primary key or an `id` field key by `(storage_label, primary_key)` (an `id`-only model keys on `(storage_label, id)`); only nodes with neither a declared primary key nor an `id` field fall back to raw `id(n)`. SQL/PGQ, DuckPGQ, and ISO GQL project no element identity and key nodes by `(storage_label, primary_key)` (or `id` fallback) where available. Relationships use native element identity where available and a declared primary key otherwise (FalkorDB prefers a declared primary key when present). A `(storage_label, primary_key)` index supports `session.get(...)` and matches PK-known objects to element-keyed instances. Rows with no usable key (no element identity and no primary key or `id`) hydrate without registration.
- **Memory retention**: clean mapped objects are held weakly (`WeakValueDictionary`). A mapped node with unflushed edits is also held strongly until `flush()` or `save()` clears its dirty state (or `clear()`, `evict()`, or rollback discards it); a mapped relationship with unflushed edits is held strongly until `clear()`, `evict()`, or rollback. Long read loops therefore do not grow the map without bound.
- **Scope cleanup and rollback**: `session.clear()` drops every mapped object, index entry, pending flush registration and loaded relationship cache; `session.evict(entity)` removes one object and any loaded relationship caches that reference it; `session.close()` clears the map. A `session.transaction()` or `session.unit_of_work()` snapshots tracked state at begin and at each savepoint: rollback restores values, dirty fields, element metadata and map membership for pre-existing objects, removes objects loaded or registered inside the scope, and restores/clears loaded relationship caches; commit keeps them. `UnitOfWork` emits `UNIT_OF_WORK_IDENTITY_MAP_DISABLED` when the map is off.
- **Eager loading and loaded relationship caches**: `selectinload(...)` hydrates targets and edges through the identity map when enabled and populates per-instance relationship caches so later `.all()`, `.first()`, `.one()`, and `.with_edges()` calls perform no extra I/O, including an empty `[]` for parents with zero neighbors. Lazy relationship navigation and `with_edges()` hydrate through the identity map but do not populate a cache by themselves; only `selectinload` (or refreshing an existing cache entry with `refresh=True`) does. Loaded caches invalidate on `flush()` of staged `connect()`/`disconnect()`, `session.clear()`, `session.evict()`, and transaction/unit-of-work rollback, but not after bulk ingestion, `Query` writes, or raw `session.execute(...)`; use `refresh=True` or `session.clear()` after those. With `enable_identity_map=False`, `selectinload` still populates per-instance caches and stops at the configured path depth, but shared targets and cycle back-edges are separate instances; its hydrated targets and edges are attached to the session but not registered for flush.

**Non-guarantees**
- The identity map is not shared across sessions, processes, or threads; each session owns its map. With `enable_identity_map=False` (or `VOYAGER_IDENTITY_MAP=false`), `session.get(...)` returns `None`, loads are not deduplicated, and `session.query(Model)`, relationship navigation (`.all()`, `.first()`, `.one()`, `.filter()`, `.with_edges()`, sync or async), and `selectinload` return fresh instances attached to the session but not registered for flush; explicit `session.register(entity)` calls and `entity.save()` still write on `flush()`.
- Raw `session.execute(...)`, `session.query(Model).execute()`, streams (`session.stream(...)`, `transaction.stream(...)`) and columnar exports (`execute_to_polars()`, `execute_to_arrow()`) do not hydrate or register entities. `session.execute(...)` returns raw immutable `GraphNode`/`GraphRelationship` values that you bind with `session.hydrate(...)`. Bulk paths (`run_bulk`, `bulk_create`, `bulk_upsert`, `bulk_create_relationships`, CSV/Parquet ingestion, and property `flush()`/`save()` writes), plus `Query.create` / `Query.merge` / `Query.delete`, do not populate the identity map, refresh already-mapped objects, or invalidate loaded relationship caches; the one exception is a `flush()` that writes staged `connect()`/`disconnect()` operations, which does invalidate them as stated above.
- Returning a mapped object does not refresh its values from the loaded row: pending in-memory edits are kept. A hydrated relationship with neither element identity nor a declared primary key is not mapped and cannot be mutated (`NO_ELEMENT_IDENTITY`); a PK-less relationship model on SQL/PGQ/DuckPGQ is likewise not mapped.
- On FalkorDB, nodes with neither a declared primary key nor an `id` field key on raw integer `id(n)`, which the engine can reuse after deletion; call `session.evict(node)` after deleting such a node before loading another node with the same storage label. Reuse by a different label/model evicts the stale entry automatically. Flushing does not write standalone relationship property edits (use relationship navigation `connect()`/`disconnect()` or `Query`).
"""

from __future__ import annotations

import os
import socket

from voyager_ogm import Field, Mapped, MockBridge, Node, Session, node


@node(label="Customer")
class Customer(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    balance: Mapped[float] = Field(default=0.0)
    tier: Mapped[str] = Field(default="Standard")


def _port_open(host: str, port: int, timeout: float = 2.0) -> bool:
    """Returns True when a TCP port accepts connections."""
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def run_live_transaction() -> None:
    """Demonstrates a real database transaction against Neo4j when available.

    Skips silently when Neo4j is unreachable or the neo4j package is missing.
    """
    host = os.getenv("NEO4J_HOST") or os.environ.get("VOYAGER_HOST", "127.0.0.1")
    port = int(os.getenv("NEO4J_PORT", "7687"))
    if not _port_open(host, port):
        print(f"--- [7] Real Database Transaction (skipped: no Neo4j on {host}:{port}) ---\n")
        return
    try:
        from neo4j import GraphDatabase
    except ImportError:
        print("--- [7] Real Database Transaction (skipped: neo4j package not installed) ---\n")
        return

    uri = os.getenv("NEO4J_URI", f"bolt://{host}:{port}")
    password = os.getenv("NEO4J_PASSWORD", "voyagerpass123")
    driver = GraphDatabase.driver(uri, auth=("neo4j", password))
    session = Session(bridge=driver, dialect="cypher")
    try:
        driver.verify_connectivity()
        session.execute("MATCH (n:TxDemo) DETACH DELETE n")

        print("--- [7] Real Database Transaction: Rollback ---")
        try:
            with session.transaction() as tx:
                print(f"Transaction state inside block: {tx.state}")
                session.execute("CREATE (:TxDemo {name: 'RolledBack'})")
                raise RuntimeError("Simulated failure after the write")
        except RuntimeError as err:
            print(f"Caught expected error: {err}")
            print(f"Transaction state after rollback: {tx.state}")

        count = session.execute("MATCH (n:TxDemo) RETURN count(n) AS count")[0]["count"]
        print(f"Rows after rollback: {count}")
        assert count == 0

        print("\n--- [8] Real Database Transaction: Commit ---")
        with session.transaction() as tx:
            session.execute("CREATE (:TxDemo {name: 'Committed'})")
        count = session.execute("MATCH (n:TxDemo) RETURN count(n) AS count")[0]["count"]
        print(f"Transaction state after commit: {tx.state}")
        print(f"Rows after commit: {count}")
        assert count == 1
        session.execute("MATCH (n:TxDemo) DETACH DELETE n")
        print("Live transaction demonstration completed.\n")
    finally:
        session.close()


def main() -> None:
    print("=== Voyager OGM: Unit of Work & Identity Map ===\n")

    mock_bridge = MockBridge()
    session = Session(bridge=mock_bridge, dialect="cypher")
    assert session.identity_map_enabled

    # -------------------------------------------------------------------------
    # 1. Unit of Work Lifecycle: Auto-Commit & Rollback
    # -------------------------------------------------------------------------
    print("--- [1] Clean Unit of Work Auto-Commit ---")
    with session.unit_of_work() as uow:
        print(f"Unit of Work ID: {uow.id}, State: {uow.state}, Active: {uow.is_active}")
        # Perform transactional operations...
    print(f"After clean block exit -> State: {uow.state}, Active: {uow.is_active}\n")

    print("--- [2] Unit of Work Auto-Rollback on Exception ---")
    try:
        with session.unit_of_work() as uow_fail:
            print(f"Unit of Work ID: {uow_fail.id}, State: {uow_fail.state}")
            raise RuntimeError("Simulated transient network failure during processing")
    except RuntimeError as err:
        print(f"Caught expected error: {err}")
    print(f"After exception -> State: {uow_fail.state}, Active: {uow_fail.is_active}\n")

    # -------------------------------------------------------------------------
    # 2. Identity Map Registration & In-Memory Deduplication
    # -------------------------------------------------------------------------
    print("--- [3] Identity Map & Entity Deduplication ---")
    alice = Customer(id="c_101", name="Alice", balance=1500.0, tier="Gold")
    session.register(alice, is_clean=True)

    # Subsequent get() returns the exact same in-memory Python object
    cached_alice = session.get(Customer, "c_101")
    assert cached_alice is alice
    print(
        f"Retrieved Customer from Identity Map: {cached_alice.get('name')} "
        f"(id: {cached_alice.get('id')})"
    )
    print(
        f"In-memory object identity confirmed: (alice is cached_alice) == {alice is cached_alice}\n"
    )

    # -------------------------------------------------------------------------
    # 3. Rollback Restores In-Memory Entity State
    # -------------------------------------------------------------------------
    print("--- [4] Rollback Restores Entity Values ---")
    print(f"Before unit of work: balance={alice.get('balance')}, tier={alice.get('tier')}")
    try:
        with session.unit_of_work():
            alice.balance = 9999.0
            alice.tier = "Platinum"
            print(f"Inside unit of work: balance={alice.get('balance')}, tier={alice.get('tier')}")
            raise RuntimeError("Simulated failure after mutating Alice")
    except RuntimeError as err:
        print(f"Caught expected error: {err}")

    print(f"After rollback:      balance={alice.get('balance')}, tier={alice.get('tier')}")
    assert alice.get("balance") == 1500.0
    assert alice.get("tier") == "Gold"
    assert alice.dirty_fields == {}
    print("Entity values were restored to the begin snapshot.\n")

    # -------------------------------------------------------------------------
    # 4. Nested Savepoint Support
    # -------------------------------------------------------------------------
    print("--- [5] Two-Layer Savepoint Rollback ---")
    with session.unit_of_work() as uow_main:
        print(f"Main unit of work {uow_main.id} started.")
        alice.balance = 2000.0

        # Isolated sub-operation protected by a savepoint
        try:
            with uow_main.savepoint("sub_payment_checkpoint"):
                print("  Inside savepoint 'sub_payment_checkpoint'")
                alice.balance = 2500.0
                raise ValueError("Payment provider rejected card")
        except ValueError as err:
            print(f"  Handled sub-operation exception: {err}")
            print(f"  Savepoint rolled back, but main uow remains: {uow_main.state}")

        # Savepoint rollback restores the balance captured at savepoint creation
        assert alice.get("balance") == 2000.0
        assert uow_main.is_active
    print(f"Main unit of work committed successfully: {uow_main.state}")
    print(f"Pending dirty state kept for flush: {alice.dirty_fields}\n")

    # -------------------------------------------------------------------------
    # 5. Dirty Property Tracking & Vectorized Batch Flush
    # -------------------------------------------------------------------------
    print("--- [6] Vectorized Batch Flush ---")
    bob = Customer(id="c_102", name="Bob", balance=500.0, tier="Silver")
    session.register(bob, is_clean=True)

    # Mutate tracked instances in memory
    bob.tier = "Gold"

    print(f"Alice dirty properties: {alice.dirty_fields}")
    print(f"Bob dirty properties:   {bob.dirty_fields}")

    # session.flush() compiles all dirty updates into vectorized UNWIND statements per model
    flush_results = session.flush()
    print(f"Flush generated {len(flush_results)} vectorized batch execution result(s):")
    for res in flush_results:
        print(f"  Statement: {res.statement} (records: {res.total_records})")

    # After flush, dirty fields are cleared
    assert alice.dirty_fields == {}
    assert bob.dirty_fields == {}
    print("\nDirty state cleared post-flush.")

    # -------------------------------------------------------------------------
    # 6. Real Database Transactions (live, skipped when no engine is reachable)
    # -------------------------------------------------------------------------
    run_live_transaction()

    print("\n[SUCCESS] Unit of Work & Identity Map demonstration completed successfully.")


if __name__ == "__main__":
    main()
