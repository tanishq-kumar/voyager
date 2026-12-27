"""Voyager OGM: Bounded Result Streaming over a Shop Graph.

Teaches:
    - Modelling a shop (`Customer` -[:PURCHASED {amount, purchased_at}]-> `Product`)
      with `Node` / `Relationship` classes and `Field`s
    - Building the traversal and its revenue aggregate with `Query`, compiling the
      same models for openCypher, Apache AGE, and SQL/PGQ (DuckPGQ), and creating
      the DuckPGQ property graph from the model-generated node and edge tables
    - Streaming in bounded `fetch_size` batches with `Session.stream()` /
      `AsyncSession.stream()` / `Transaction.stream()`
    - `ResultStream` / `AsyncResultStream`: `dicts`, `arrow`, and `polars` batches,
      `iter_rows()`, `iter_batches()`, and `to_arrow_reader()`
    - Exporting 200,000 embedded DuckDB purchase edges to Parquet with flat
      memory instead of materializing the whole result through `execute()`
    - Ending a stream early with `break` inside `with`, then reusing the session
    - Streaming inside a transaction, including the fail-fast guard on `tx.execute()`
    - Async iteration with `async for` over `AsyncSession.stream()`
    - Optional live streaming from Neo4j (7687) and Apache AGE (5455)

Why stream instead of `execute()`:
    `execute()` materializes every row before your code sees the first one, so a
    large scan costs memory proportional to the result size. A stream pulls at
    most `fetch_size` rows at a time, so you can export, aggregate, or feed a
    pipeline with a bounded working set. For small OLTP reads, `execute()` is
    still the right tool: streams pay one round trip per batch.

    FalkorDB has no server-side cursor. Its `Session.stream()` receives the whole
    RESP reply and then hands it out in batches, so the same code works there but
    memory still grows with the result size. Neo4j, Memgraph, PostgreSQL/AGE, and
    DuckDB pull incrementally, so memory stays flat.

    Embedded DuckDB streams the compiled query too: the offline sections build a
    DuckPGQ property graph over the node and edge tables generated from the same
    models, then stream the compiled SQL/PGQ `GRAPH_TABLE` statement. DuckPGQ is
    a community extension; when it cannot be loaded, the example prints one note
    and streams the equivalent SQL join so every section still runs. The live
    section runs the `Query` itself on Neo4j or Apache AGE.

Prerequisites:
    - Engine: None (embedded DuckDB, runs offline)
    - Live section (optional): Neo4j on 7687 and/or Apache AGE on 5455,
      database `voyager_graph`, host from `VOYAGER_HOST` (default `localhost`)
    - Extras: `duckdb` (required for the offline sections); `neo4j` and `psycopg`
      are optional for the live section
    - DuckPGQ (optional): `INSTALL duckpgq FROM community;` once, which needs
      network; without it the offline sections use the SQL join fallback

Run with:
    `uv run python examples/python/33_result_streaming.py`
"""

from __future__ import annotations

import asyncio
import gc
import math
import os
import socket
import tempfile
import time
import tracemalloc
import uuid
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pyarrow as pa
import pyarrow.parquet as pq
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    SchemaManager,
    Session,
    create_bridge,
    node,
    relationship,
)

ROWS = 200_000
CUSTOMERS = 5_000
PRODUCTS = 250
BATCH_SIZE = 10_000

LIVE_EDGES = 2_000
LIVE_CUSTOMERS = 200
LIVE_PRODUCTS = 20
LIVE_FETCH_SIZE = 500

ASYNC_EDGES = 5_000
ASYNC_CUSTOMERS = 200
ASYNC_PRODUCTS = 20

GRAPH_NAME = "shop_graph"

# The SQL join fallback for (Customer)-[:PURCHASED]->(Product). It is only used
# when DuckPGQ cannot be loaded; otherwise the sections stream the compiled
# SQL/PGQ `GRAPH_TABLE` statement over the property graph built below. The join
# follows the same node and edge keys generated from the models.
PURCHASE_SCAN_SQL = (
    "SELECT c.id AS customer_id, c.name AS customer, "
    "p.id AS product_id, p.name AS product, e.amount, e.purchased_at "
    "FROM purchased AS e "
    "JOIN customer AS c ON c.id = e.src_id "
    "JOIN product AS p ON p.id = e.dst_id "
    "ORDER BY e.purchased_at"
)
REVENUE_SQL = (
    "SELECT p.name AS product, e.amount FROM purchased AS e JOIN product AS p ON p.id = e.dst_id"
)
AMOUNT_SQL = "SELECT amount FROM purchased"


# Step 1: Define the shop graph entities.
@node(label="Customer")
class Customer(Node):
    """A shop customer."""

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


@node(label="Product")
class Product(Node):
    """Something the shop sells."""

    id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()


@relationship(type_name="PURCHASED", source_node=Customer, target_node=Product)
class Purchased(Relationship):
    """One purchase edge; `purchased_at` is epoch seconds.

    The property is not called `at` because SQL reserves the `AT` keyword
    (`AT TIME ZONE`), which would need quoting in every SQL target.
    """

    amount: Mapped[float] = Field()
    purchased_at: Mapped[int] = Field()


# Step 2: Build the queries once; every engine and every section reuses them.
def purchases_query(min_customer_id: int | None = None) -> Query:
    """Builds the (Customer)-[:PURCHASED]->(Product) scan used by every section."""
    customer = Customer.alias("c")
    product = Product.alias("p")
    purchase = Purchased.alias("e")
    query = Query.match(customer).to(purchase).node(product)
    if min_customer_id is not None:
        query = query.where(customer.id >= min_customer_id)
    return query.return_(
        customer_id=customer.id,
        customer=customer.name,
        product_id=product.id,
        product=product.name,
        amount=purchase.amount,
        purchased_at=purchase.purchased_at,
    ).order_by(purchase.purchased_at)


def revenue_query() -> Query:
    """Builds the per-product revenue aggregate the running total reproduces."""
    customer = Customer.alias("c")
    product = Product.alias("p")
    purchase = Purchased.alias("e")
    # `purchase.amount.sum()` is an AggregationExpr, so the SQL/PGQ emitter can
    # push the SUM into the `GRAPH_TABLE` query and add the required GROUP BY.
    return (
        Query.match(customer)
        .to(purchase)
        .node(product)
        .return_(product=product.name, revenue=purchase.amount.sum())
    )


def amounts_query() -> Query:
    """Builds the minimal purchase projection the Polars section vectorizes."""
    customer = Customer.alias("c")
    product = Product.alias("p")
    purchase = Purchased.alias("e")
    return Query.match(customer).to(purchase).node(product).return_(amount=purchase.amount)


def _try_enable_duckpgq(bridge: Any) -> bool:
    """Loads DuckPGQ, trying one INSTALL, and returns False instead of raising.

    DuckPGQ is a community extension. `ensure_duckpgq(install=True)` first tries
    `LOAD duckpgq;` and only runs `INSTALL duckpgq FROM community;` (which needs
    network) when the extension is missing. A machine without it still runs the
    offline sections through the SQL join fallback.
    """
    if os.environ.get("VOYAGER_EXAMPLE_NO_DUCKPGQ") == "1":
        return False
    try:
        bridge.ensure_duckpgq(install=True)
        return True
    except Exception:
        return False


def _stream_statement(query: Query, fallback_sql: str, *, duckpgq: bool) -> str:
    """Returns the compiled SQL/PGQ statement, or its SQL join fallback."""
    if duckpgq:
        return query.compile("sql_pgq", graph_name=GRAPH_NAME).statement
    return fallback_sql


def _port_open(host: str, port: int, timeout: float = 2.0) -> bool:
    """Returns True when a TCP port accepts connections."""
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def _measure_peak_mib(run: Callable[[], None]) -> float:
    """Runs ``run`` and returns the peak Python heap growth in MiB.

    ``tracemalloc`` tracks allocations made through the Python allocator
    (row dictionaries, slices, and table wrappers). Arrow buffers that engines
    hand back are native allocations, so this measures the Python-side working
    set: the part that `execute()` grows with the result size and a stream keeps
    bounded by `fetch_size`.
    """
    gc.collect()
    tracemalloc.start()
    tracemalloc.reset_peak()
    before, _ = tracemalloc.get_traced_memory()
    try:
        run()
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    return (peak - before) / (1024 * 1024)


def _format_heap(mib: float) -> str:
    """Formats a MiB figure so a near-zero stream growth is visible in KiB."""
    if mib < 1.0:
        return f"{mib * 1024:.0f} KiB"
    return f"{mib:.1f} MiB"


def _export_with_stream(session: Session, statement: str, path: Path) -> tuple[int, int]:
    """Writes the purchase scan to Parquet one `fetch_size` Arrow batch at a time."""
    rows = 0
    batches = 0
    with session.stream(statement, fetch_size=BATCH_SIZE, as_format="arrow") as stream:
        reader = stream.to_arrow_reader()
        with pq.ParquetWriter(path, reader.schema) as writer:
            for batch in reader:
                if batch.num_rows == 0:
                    continue
                writer.write_batch(batch)
                rows += batch.num_rows
                batches += 1
    return rows, batches


def _export_with_execute(session: Session, statement: str, path: Path) -> int:
    """Writes the same scan to Parquet after `execute()` materialized every row."""
    rows = session.execute(statement).all()
    writer: pq.ParquetWriter | None = None
    try:
        for start in range(0, len(rows), BATCH_SIZE):
            table = pa.Table.from_pylist(rows[start : start + BATCH_SIZE])
            if writer is None:
                writer = pq.ParquetWriter(path, table.schema)
            writer.write_table(table)
    finally:
        if writer is not None:
            writer.close()
    return len(rows)


def _revenue_from_statement(session: Session, statement: str) -> tuple[dict[str, float], int]:
    """Streams a per-row or pre-aggregated revenue statement into a product dict."""
    revenue: dict[str, float] = {}
    rows_seen = 0
    with session.stream(statement, fetch_size=2_000) as stream:
        for row in stream.iter_rows():
            rows_seen += 1
            if "revenue" in row:
                revenue[row["product"]] = revenue.get(row["product"], 0.0) + float(row["revenue"])
            else:
                revenue[row["product"]] = revenue.get(row["product"], 0.0) + row["amount"]
    return revenue, rows_seen


def _revenue_matches(left: dict[str, float], right: dict[str, float]) -> bool:
    """Compares two revenue aggregates with a small floating-point tolerance."""
    if set(left) != set(right):
        return False
    return all(math.isclose(left[name], right[name], rel_tol=1e-9, abs_tol=1e-9) for name in left)


def _print_model_preview(duckpgq: bool) -> None:
    """Prints one model compiled for each graph target beside the DuckDB stream target."""
    print("--- [1] The shop graph: one model, three query targets ---")
    print("  openCypher (Neo4j / Memgraph / FalkorDB):")
    print(f"    {purchases_query().compile('cypher').statement}")
    print("  Apache AGE (PostgreSQL 5455):")
    print(f"    {purchases_query().compile('age', graph_name=GRAPH_NAME).statement}")
    label = "streamed" if duckpgq else "DuckPGQ unavailable, SQL join fallback"
    print(f"  SQL/PGQ (DuckPGQ on DuckDB, {label}):")
    print(f"    {_stream_statement(purchases_query(), PURCHASE_SCAN_SQL, duckpgq=duckpgq)}")
    print("  Revenue aggregate (openCypher):")
    print(f"    {revenue_query().compile('cypher').statement}")
    print("  Revenue aggregate (SQL/PGQ):")
    print(f"    {_stream_statement(revenue_query(), REVENUE_SQL, duckpgq=duckpgq)}\n")


def _offline_duckdb(tmp_dir: Path) -> bool:
    """Runs every offline section against embedded DuckDB.

    Returns:
        Whether DuckPGQ loaded, so the async section can use the same target.
    """
    bridge = create_bridge("duckdb://:memory:")
    session = Session(
        bridge=bridge,
        dialect="duckpgq",
        graph_name=GRAPH_NAME,
    )
    try:
        duckpgq = _try_enable_duckpgq(bridge)
        if not duckpgq:
            print(
                "  note: DuckPGQ is unavailable (or disabled with "
                "VOYAGER_EXAMPLE_NO_DUCKPGQ=1); streaming the equivalent SQL join. "
                "Install it once with `INSTALL duckpgq FROM community;` to stream "
                "the compiled SQL/PGQ statement."
            )
        _print_model_preview(duckpgq)

        # ----------------------------------------------------------------
        # 2. Seed the node and edge tables from the model table DDL.
        # ----------------------------------------------------------------
        print(f"--- [2] Embedded DuckDB: seed {ROWS:,} purchase edges ---")
        for statement in SchemaManager.generate_table_ddl(
            Customer, Product, Purchased, dialect="duckdb"
        ):
            session.execute(statement)
        print("  tables generated from the models: customer, product, purchased")
        session.execute(
            "INSERT INTO customer "
            f"SELECT i, 'customer_' || i FROM range(1, {CUSTOMERS + 1}) AS t(i)"
        )
        session.execute(
            f"INSERT INTO product SELECT i, 'product_' || i FROM range(1, {PRODUCTS + 1}) AS t(i)"
        )
        session.execute(
            "INSERT INTO purchased (src_id, dst_id, amount, purchased_at) "
            f"SELECT 1 + (i % {CUSTOMERS}), 1 + (i % {PRODUCTS}), "
            f"((i % 1997) + 1) * 0.25, i FROM range(1, {ROWS + 1}) AS t(i)"
        )
        seeded = session.execute(
            "SELECT (SELECT count(*) FROM customer) AS customers, "
            "(SELECT count(*) FROM product) AS products, "
            "(SELECT count(*) FROM purchased) AS purchases"
        ).all()[0]
        print(
            f"  seeded rows: {seeded['customers']:,} customers, "
            f"{seeded['products']:,} products, {seeded['purchases']:,} purchases"
        )
        if duckpgq:
            pgq_ddl = SchemaManager.generate_pgq_ddl(
                GRAPH_NAME, Customer, Product, Purchased, dialect="duckdb"
            )
            session.execute(pgq_ddl)
            print("  property graph created from the model tables:")
            for line in pgq_ddl.splitlines():
                print(f"    {line}")
            print()
        else:
            print("  property graph skipped: DuckPGQ is unavailable\n")

        # ----------------------------------------------------------------
        # 3. Parquet export: streaming vs execute(), same output shape.
        # ----------------------------------------------------------------
        scan_statement = _stream_statement(purchases_query(), PURCHASE_SCAN_SQL, duckpgq=duckpgq)
        print("--- [3] Parquet export: bounded stream vs execute() ---")
        print(f"  streamed statement: {scan_statement}")
        stream_path = tmp_dir / "purchases_stream.parquet"
        execute_path = tmp_dir / "purchases_execute.parquet"

        stream_rows, stream_batches = 0, 0
        execute_rows = 0

        def run_stream_export() -> None:
            nonlocal stream_rows, stream_batches
            stream_rows, stream_batches = _export_with_stream(session, scan_statement, stream_path)

        def run_execute_export() -> None:
            nonlocal execute_rows
            execute_rows = _export_with_execute(session, scan_statement, execute_path)

        stream_peak = _measure_peak_mib(run_stream_export)
        execute_peak = _measure_peak_mib(run_execute_export)

        stream_meta = pq.ParquetFile(stream_path).metadata
        execute_meta = pq.ParquetFile(execute_path).metadata
        print(
            f"  stream  : {stream_rows:,} rows in {stream_batches} batches, "
            f"peak Python heap +{_format_heap(stream_peak)}"
        )
        print(
            f"  execute : {execute_rows:,} rows materialized first, "
            f"peak Python heap +{_format_heap(execute_peak)}"
        )
        print(
            "  parquet : "
            f"stream={stream_meta.num_rows:,} rows / {stream_meta.num_row_groups} row groups, "
            f"execute={execute_meta.num_rows:,} rows / {execute_meta.num_row_groups} row groups"
        )
        print(
            "  why     : the stream holds one batch at a time; execute() holds "
            "every row dictionary before writing\n"
        )

        # ----------------------------------------------------------------
        # 4. First N rows with an early break: the context manager closes.
        # ----------------------------------------------------------------
        print("--- [4] First rows with an early break ---")
        print(f"  streamed statement: {scan_statement}")
        with session.stream(scan_statement, fetch_size=5) as stream:
            print(
                f"  columns available before the first batch: {stream.columns}\n"
                f"  server streaming: {stream.is_server_streaming}"
            )
            rows_read = 0
            for batch in stream:
                rows_read += len(batch)
                print(f"  first batch size: {len(batch):,}")
                if rows_read >= 5:
                    break
        print(f"  read {rows_read} rows, then left the with block early")
        print(
            f"  after close: is_closed={stream.is_closed}, "
            f"active streams={session.active_stream_count}"
        )
        follow_up = session.execute("SELECT count(*) AS n FROM purchased").all()
        print(f"  follow-up execute() on the same session: {follow_up[0]['n']:,} rows\n")

        # ----------------------------------------------------------------
        # 5. iter_rows(): row-by-row processing with a running aggregate.
        # ----------------------------------------------------------------
        print("--- [5] iter_rows(): revenue per product over 200,000 purchases ---")
        # Keep one row-level join scan as the baseline for the compiled aggregate.
        join_revenue, join_rows = _revenue_from_statement(session, REVENUE_SQL)
        revenue_statement = _stream_statement(revenue_query(), REVENUE_SQL, duckpgq=duckpgq)
        revenue = join_revenue
        if duckpgq:
            revenue, revenue_rows = _revenue_from_statement(session, revenue_statement)
            matches = _revenue_matches(join_revenue, revenue)
            print(
                f"  join baseline: {join_rows:,} rows, {len(join_revenue):,} products, "
                f"total revenue: {sum(join_revenue.values()):,.2f}"
            )
            print(
                f"  SQL/PGQ aggregate: {revenue_rows:,} rows, {len(revenue):,} products, "
                f"total revenue: {sum(revenue.values()):,.2f}"
            )
            print(f"  matches the join baseline: {'yes' if matches else 'NO'}")
        else:
            print(
                f"  rows: {join_rows:,}, distinct products: {len(revenue):,}, "
                f"total revenue: {sum(revenue.values()):,.2f}"
            )
        print(f"  streamed statement: {revenue_statement}")
        top_products = sorted(revenue.items(), key=lambda item: item[1], reverse=True)[:3]
        for name, total in top_products:
            print(f"  {name}: {total:,.2f}")
        print(f"  same aggregate as a graph query: {revenue_query().compile('cypher').statement}\n")

        # ----------------------------------------------------------------
        # 6. Polars batches: vectorized work per batch without copying rows.
        # ----------------------------------------------------------------
        print("--- [6] Polars batches (as_format='polars') ---")
        amount_statement = _stream_statement(amounts_query(), AMOUNT_SQL, duckpgq=duckpgq)
        print(f"  streamed statement: {amount_statement}")
        polars_batches, polars_total = 0, 0.0
        first_shape: tuple[int, int] = (0, 0)
        with session.stream(
            amount_statement,
            fetch_size=25_000,
            as_format="polars",
        ) as stream:
            for frame in stream:
                if polars_batches == 0:
                    first_shape = frame.shape
                polars_batches += 1
                polars_total += float(frame["amount"].sum())
        print(
            f"  {polars_batches} Polars batches, first shape={first_shape}, "
            f"sum(amount)={polars_total:,.2f}\n"
        )

        # ----------------------------------------------------------------
        # 7. A stream inside a transaction: fail-fast, then success.
        # ----------------------------------------------------------------
        print("--- [7] Stream inside a transaction ---")
        print(f"  streamed statement: {scan_statement}")
        with session.transaction() as tx:
            tx.execute(
                "CREATE OR REPLACE TABLE recent_purchases AS "
                "SELECT src_id, dst_id, amount, purchased_at FROM purchased "
                "ORDER BY purchased_at DESC LIMIT 5000"
            )
            with tx.stream(scan_statement, fetch_size=1_000) as stream:
                first_batch = next(iter(stream))
                print(f"  first in-transaction batch: {len(first_batch):,} rows")
                try:
                    tx.execute("SELECT 1")
                except RuntimeError as err:
                    print(f"  tx.execute() while open -> RuntimeError: {err}")
            tx_rows = tx.execute("SELECT count(*) AS n FROM recent_purchases").all()[0]["n"]
            print(f"  tx.execute() after close -> {tx_rows:,} rows\n")
    finally:
        session.close()
    return duckpgq


async def _async_section(duckpgq: bool) -> None:
    """Streams the compiled SQL/PGQ purchase query with AsyncSession and `async for`."""
    print("--- [8] AsyncSession.stream() with async for ---")
    bridge = create_bridge("duckdb://:memory:", is_async=True)
    session = AsyncSession(
        bridge=bridge,
        dialect="duckpgq",
        graph_name=GRAPH_NAME,
    )
    ready = duckpgq and _try_enable_duckpgq(bridge)
    try:
        for statement in SchemaManager.generate_table_ddl(
            Customer, Product, Purchased, dialect="duckdb"
        ):
            await session.execute(statement)
        await session.execute(
            "INSERT INTO customer "
            f"SELECT i, 'customer_' || i FROM range(1, {ASYNC_CUSTOMERS + 1}) AS t(i)"
        )
        await session.execute(
            "INSERT INTO product "
            f"SELECT i, 'product_' || i FROM range(1, {ASYNC_PRODUCTS + 1}) AS t(i)"
        )
        await session.execute(
            "INSERT INTO purchased (src_id, dst_id, amount, purchased_at) "
            f"SELECT 1 + (i % {ASYNC_CUSTOMERS}), 1 + (i % {ASYNC_PRODUCTS}), "
            f"CAST(((i % 97) + 1) * 0.5 AS DOUBLE), i "
            f"FROM range(1, {ASYNC_EDGES + 1}) AS t(i)"
        )
        if ready:
            await session.execute(
                SchemaManager.generate_pgq_ddl(
                    GRAPH_NAME, Customer, Product, Purchased, dialect="duckdb"
                )
            )
        statement = _stream_statement(purchases_query(), PURCHASE_SCAN_SQL, duckpgq=ready)
        print(f"  streamed statement: {statement}")
        batches, rows, amount_total = 0, 0, 0.0
        async with session.stream(statement, fetch_size=500) as stream:
            async for batch in stream:
                batches += 1
                rows += len(batch)
                amount_total += sum(row["amount"] for row in batch)
        print(
            f"  async streamed {rows:,} rows in {batches} batches, "
            f"sum(amount)={amount_total:,.2f}\n"
        )
    finally:
        await session.close()


def _live_base_id() -> int:
    """Returns a per-run id base so concurrent runs never share shop keys."""
    return 8_000_000_000 + uuid.uuid4().int % 1_000_000_000


def _seed_live_shop(session: Session, base: int) -> None:
    """Seeds the shop graph through OGM bulk plans under the `base` id range."""
    customers = [{"id": base + i, "name": f"customer_{i}"} for i in range(1, LIVE_CUSTOMERS + 1)]
    products = [{"id": base + i, "name": f"product_{i}"} for i in range(1, LIVE_PRODUCTS + 1)]
    purchases = [
        {
            "from_id": base + 1 + (i % LIVE_CUSTOMERS),
            "to_id": base + 1 + (i % LIVE_PRODUCTS),
            "amount": round(1.0 + (i % 97) * 0.5, 2),
            "purchased_at": i,
        }
        for i in range(1, LIVE_EDGES + 1)
    ]
    session.run_bulk(session.bulk_create(Customer, customers, batch_size=LIVE_FETCH_SIZE))
    session.run_bulk(session.bulk_create(Product, products, batch_size=LIVE_FETCH_SIZE))
    session.run_bulk(
        session.bulk_create_relationships(
            Purchased,
            purchases,
            from_label="Customer",
            from_key="id",
            to_label="Product",
            to_key="id",
            properties=["amount", "purchased_at"],
            batch_size=LIVE_FETCH_SIZE,
        )
    )


def _delete_live_shop(session: Session, base: int) -> None:
    """Deletes only this run's customers and products, and their edges."""
    customer = Customer.alias("c")
    product = Product.alias("p")
    session.execute(
        Query.match(customer)
        .where(customer.id >= base, customer.id <= base + LIVE_CUSTOMERS)
        .detach_delete(customer)
    )
    session.execute(
        Query.match(product)
        .where(product.id >= base, product.id <= base + LIVE_PRODUCTS)
        .detach_delete(product)
    )


def _stream_live_query(session: Session, query: Query, label: str) -> None:
    """Streams one Query-built graph read and reports first-batch and total time."""
    # Warm up first: opening the connection, authenticating and planning a cold
    # query can take far longer than the stream itself, and would otherwise show
    # up as "time to first batch".
    warm_up = Customer.alias("w")
    session.execute(Query.match(warm_up).return_(warm_up.id).limit(1))
    started = time.perf_counter()
    first_batch_at: float | None = None
    rows, batches = 0, 0
    with session.stream(query, fetch_size=LIVE_FETCH_SIZE) as stream:
        for batch in stream:
            if first_batch_at is None:
                first_batch_at = time.perf_counter() - started
            rows += len(batch)
            batches += 1
    total = time.perf_counter() - started
    first_ms = (first_batch_at or 0.0) * 1_000
    print(
        f"  {label}: {rows:,} rows in {batches} batches, "
        f"first batch {first_ms:.1f} ms, total {total * 1_000:.1f} ms"
    )


def _stream_live_neo4j(host: str) -> bool:
    """Seeds a dedicated id range in Neo4j, streams it with Cypher, then deletes it."""
    if not _port_open(host, 7687):
        print(
            f"[SKIP] Neo4j is not reachable on {host}:7687 "
            "(start it with your Compose runner, or set VOYAGER_HOST)"
        )
        return False
    session: Session | None = None
    base = _live_base_id()
    try:
        session = Session(f"bolt://neo4j:voyagerpass123@{host}:7687", dialect="cypher")
        _seed_live_shop(session, base)
        _stream_live_query(session, purchases_query(min_customer_id=base), "neo4j")
        return True
    except Exception as err:
        print(f"[SKIP] Neo4j connected but failed: {err}")
        return False
    finally:
        if session is not None:
            try:
                _delete_live_shop(session, base)
            except Exception as err:
                print(f"  cleanup warning: {err}")
            session.close()


def _stream_live_age(host: str) -> bool:
    """Seeds a dedicated AGE graph, streams the same models, then drops the graph."""
    if not _port_open(host, 5455):
        print(
            f"[SKIP] Apache AGE is not reachable on {host}:5455 "
            "(start it with your Compose runner, or set VOYAGER_HOST)"
        )
        return False
    graph = f"stream_demo_{os.getpid()}_{uuid.uuid4().hex[:8]}"
    base = _live_base_id()
    session = Session(
        f"postgresql://postgres:voyagerpass123@{host}:5455/voyager_graph",
        dialect="age",
        graph_name=graph,
    )
    try:
        session.execute(f"SELECT ag_catalog.create_graph('{graph}')")
        _seed_live_shop(session, base)
        _stream_live_query(session, purchases_query(), "age")
        return True
    except Exception as err:
        print(f"[SKIP] Apache AGE connected but failed: {err}")
        return False
    finally:
        try:
            session.execute(f"SELECT ag_catalog.drop_graph('{graph}', true)")
        except Exception as err:
            print(f"  cleanup warning: {err}")
        session.close()


def _live_section() -> None:
    """Optionally streams the same shop models from Neo4j and Apache AGE."""
    host = os.environ.get("VOYAGER_HOST", "localhost")
    print(f"--- [9] Live graph engines on {host} (optional, dedicated data removed) ---")
    tested = 0
    tested += int(_stream_live_neo4j(host))
    tested += int(_stream_live_age(host))
    if tested == 0:
        print(
            "  Note: no live engine was reachable; the offline DuckDB sections above "
            "covered the streaming API."
        )
    else:
        print(f"  Live graph streaming succeeded on {tested} engine(s).")
    print()


def main() -> None:
    print("=" * 72)
    print("Voyager OGM: Bounded Result Streaming over a Shop Graph")
    print("=" * 72)

    with tempfile.TemporaryDirectory(prefix="voyager_stream_") as tmp:
        duckpgq = _offline_duckdb(Path(tmp))

    asyncio.run(_async_section(duckpgq))
    _live_section()

    print("=" * 72)
    print("Streaming demo complete.")
    print("=" * 72)


if __name__ == "__main__":
    main()
