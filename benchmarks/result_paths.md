# Python Result-Path Benchmark Results

Empirical comparison of Voyager OGM's Python result materialization paths across engines, execution lanes (`native` Rust driver vs Python driver `bridge`), result shapes (`narrow`, `wide`, `nested`), and row counts (`1,000`, `100,000`, `1,000,000`).

> [!NOTE]
> All numbers below were captured with `just bench-results` using the `just dev` build of the native extension (`Cargo.toml` `[profile.dev]`: `opt-level = 0` for workspace crates, `1` for `voyager-ogm`, `voyager-drivers` and `voyager-pyo3`, and `2` for dependencies), Python `3.12`, Polars `1.44.1`, and PyArrow `25.0.1` on Linux with 8 CPUs. Networked engines (`neo4j`, `pg19`, `memgraph`, `falkordb`) ran over an SSH tunnel to a remote host; `duckpgq` ran embedded in-process. Each cell ran in an isolated worker subprocess (`1` memory pass with `tracemalloc` + `1` extra warmup + `5` timed repetitions without `tracemalloc`). The raw JSON is written to `benchmarks/result_paths_results.json` (gitignored); every number in the tables below comes from that capture.

> [!IMPORTANT]
> Each result-table row carries the 1-minute load average sampled at the start of the cell
> (`Load`). The ping table's `Capture load (1m)` column is instead the load at the start of
> each capture (`metadata.captured_runs[*].load_avg_1m_start` in the raw JSON), so it is per
> capture, not per cell.
> A load above half the 8 CPUs (4.0) is marked `⚠`; those timings are not like-for-like.
> `‡` marks every `pg19` 1M cell: that capture's run waited `129.6 s` for a background
> `cargo`/`rustc` build and started at load `10.63`, so its cells carry residual load. The
> per-row `Load` column is each cell's own sample; `‡` cells are not also marked `⚠`, even
> when that sample is above `4.0`.
> `†` marks a cell whose IQR is larger than its median. The previous revision called the
> largest sample `p95`; the raw summary keeps that aggregate but not the per-sample values,
> so the column here is honestly labelled `Max`. A fresh capture computes nearest-rank p95
> from the raw samples.

## Network Ping Baselines (`RETURN 1` / `SELECT 1`, 20 rounds)

| Engine | Lane | Median (ms) | Min (ms) | Max (ms) | IQR (ms) | Capture load (1m) |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| `neo4j` (5.26) | `native` | 3.56 / 4.72 | 2.74 / 2.95 | 12.94 / 18.83 | 1.05 / 1.33 | 1.02 / 0.38 |
| `neo4j` (5.26) | `bridge` | 4.78 / 3.44 | 3.39 / 2.27 | 212.17 / 10.18 | 1.26 / 0.92 | 1.02 / 0.38 |
| `pg19` (SQL/PGQ) | `native` | 3.78 | 2.76 | 88.11 | 1.19 | 10.63 ⚠ |
| `pg19` (SQL/PGQ) | `bridge` | 3.35 | 2.89 | 232.92 | 1.20 | 10.63 ⚠ |
| `memgraph` | `native` | 4.70 | 3.59 | 86.16 | 7.25 | 1.18 |
| `memgraph` | `bridge` | 10.49 | 4.51 | 109.06 | 75.82 | 1.18 |
| `falkordb` | `native` | 14.70 | 13.51 | 15.96 | 0.71 | 1.18 |
| `falkordb` | `bridge` | 14.35 | 13.18 | 17.55 | 0.98 | 1.18 |
| `duckpgq` (embedded) | `bridge` | 0.24 | 0.21 | 0.35 | 0.02 | 0.86 |

(`neo4j` lists the two capture sessions: `narrow`/`wide` and `nested`.)

## Which Result Path to Use When

| Workload / Requirement | Recommended Path | Why (Supported by Measurements) |
| :--- | :--- | :--- |
| **Analytics, DataFrames, ML features, >10k rows** | `session.execute_to_polars(q)` or `session.execute_to_arrow(q)` on `native` / `duckpgq` | Zero Python dict allocation (`0.00–0.03 MB` `tracemalloc`), lowest non-streaming RSS (`57–123 MB` at 1M narrow rows vs `691–827 MB` for `exec_dicts`), and up to **17.1M rows/s** on DuckPGQ (`58.6 ms` for 1M rows). Native `to_arrow`/`to_polars` were also `2–10x` faster than the corresponding bridge cells, but the largest gap is load-confounded: `pg19` 1M narrow `to_polars` is `1,458 ms` at load `3.66` vs `4,027 ms` at load `2.22` (2.8x), while `neo4j` 1M narrow `to_polars` is `3,400 ms` at load `0.79` vs `29,472 ms` at load `9.63` (8.7x) and is not a like-for-like ratio. Avoid `to_polars`/`to_arrow` on the `Neo4jBoltBridge` or `PostgresBridge` for large datasets: those bridges build a full Python `list[dict]` first (`659 MB` / `911 MB` RSS at 1M rows). |
| **Large row sets under tight RAM limits** | `session.stream(q, fetch_size=4_000, as_format="polars")` (or `"dicts"` for row-by-row processing) on `native` / `duckpgq` | Keeps peak RSS delta under **1 MB** (`0.65–0.67 MB` at 1M narrow rows on PG19/Neo4j `native`) and `tracemalloc` near `0.01 MB`, trading 2.1–2.7x higher wall latency over remote links for chunked `PULL`/`FETCH` round trips. **Caveat**: on `PostgresBridge` created from a URI (`autocommit=True`), `stream()` falls back to `BufferedBridgeStream` and materializes all rows in memory (`899–901 MB` RSS at 1M rows). |
| **Small/medium transactional lookups (<1k rows)** | `session.execute(q).all()` or `.mappings().all()` on `native` | At 1k narrow rows, network RTT (~3.5–15 ms) dominates; on the `pg19`/`neo4j`/`memgraph` native lanes, `exec_dicts` (`8.3–13.7 ms`) is in the same range as `to_polars` (`9.5–15.1 ms`) while returning standard Python dicts (`falkordb`/native is faster at `7.6–7.9 ms` for both). |
| **Single-column scalar extraction** | `result.scalars().all()` (small sets) or `execute_to_polars(q).to_series()` (large sets) | `ExecutionResult.scalars()` currently materializes the full `list[dict]` first (`252–310 MB` `tracemalloc` at 1M rows) and then builds a second Python list. At 1M rows on DuckPGQ, `scalars()` took `2,528 ms` (`761 MB` RSS) vs `63.6 ms` (`122 MB` RSS) for `to_polars`. |
| **Typed OGM model hydration & dirty tracking** | `RelationshipManager.filter()` / `.all()`, `session.query(Model).all()`, or `Node.from_graph_node()` | Native relationship hydration at 100k rows on `pg19`/`neo4j` costs **20–23 µs per `Node`** (`44.2k–49.9k rows/s`, `110–118 MB` `tracemalloc`, `243–277 MB` peak RSS); `pg19`/`bridge` is faster at **19–22 µs** (`45.4k–51.4k rows/s`), while `neo4j`/`bridge` costs **47–48 µs** (`20.8k–21.3k rows/s`), so bridge hydration cost is engine-specific. `from_graph_node` at 10k nested rows costs **77–78 µs** on `neo4j`/`native` (`12.8k–13.0k rows/s`) and **197–198 µs** on `neo4j`/`bridge` (`5.0k rows/s`). These are end-to-end windows: `RelationshipManager.filter()` executes the query, and the `from_graph_node` window includes `session.execute()` plus `.all()`, before the Python hydration loop. `session.query(Model)` projects declared scalar columns and hydrates typed model instances; measure it with `just bench-results --paths query_model_idmap_on,query_model_idmap_off` (narrow shape). Enable `enable_identity_map=True` when deduplication or `session.get()` lookups are needed; **note** that when `enable_identity_map=False`, `RelationshipManager._hydrate` still calls `session.register(..., is_clean=True)`, which stores strong references in `session._flush_registrations` (`214–239 MB` unreleased RSS after `del` + `gc.collect()` until `session.clear()`/`close()`), while `session.query(Model)` results are attached to the session but not registered in `_flush_registrations`. |
| **Direct `session.query(Model)` returning `Model` instances** | `session.query(Model).all()` / `.first()` / iteration | `session.query(Model)` projects every declared scalar column and returns hydrated model instances; `query_model_idmap_on`/`query_model_idmap_off` in `benchmarks/result_paths_benchmark.py` measure the narrow-shape path. Use explicitly aliased `.return_(name=Model.name)` when dictionary rows with identical keys across dialects are needed. |

## Core Scaling: `narrow` (2 scalar columns, `1k` -> `100k` -> `1M` rows)

### 1,000,000 Rows (`narrow`)

`Execute (ms)` is the wall time of `session.execute()` (query + wire + Rust row decode); `Python construct (ms)` is the following `.all()`/`.mappings().all()`/`.scalars().all()` conversion to Python objects. The two are split only on the native lane; bridge cells show one eager window.

| Engine / Lane | Path | Median (ms) | IQR (ms) | Load (1m) | Rows/s | Peak RSS Delta (MB) | `tracemalloc` peak (MB, Python allocs only) | Execute (ms) | Python construct (ms) |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `duckpgq` / `bridge` | `to_arrow` | 58.64 | 1.24 | 1.25 | 17,053,526 | 123.33 | 0.01 | — | — |
| `duckpgq` / `bridge` | `to_polars` | 63.63 | 0.98 | 1.25 | 15,715,240 | 121.72 | 0.01 | — | — |
| `duckpgq` / `bridge` | `stream_polars` | 74.73 | 2.43 | 1.25 | 13,382,044 | 111.01 | 0.05 | — | — |
| `duckpgq` / `bridge` | `stream_dicts` | 880.12 | 17.11 | 1.23 | 1,136,214 | 116.96 | 2.02 | — | — |
| `duckpgq` / `bridge` | `exec_dicts` | 2,461.65 | 8.47 | 1.03 | 406,232 | 827.01 | 306.03 | — | — |
| `duckpgq` / `bridge` | `mappings` | 2,430.60 | 8.65 | 1.07 | 411,422 | 826.79 | 306.03 | — | — |
| `duckpgq` / `bridge` | `scalars` | 2,527.65 | 28.19 | 1.12 | 395,625 | 761.21 | 306.03 | — | — |
| `pg19` / `native` | `to_polars` | 1,458.19 | 52.03 | 3.66 ‡ | 685,782 | 62.82 | 0.00 | — | — |
| `pg19` / `native` | `to_arrow` | 1,465.91 | 21.12 | 4.23 ‡ | 682,171 | 57.12 | 0.00 | — | — |
| `pg19` / `native` | `exec_dicts` | 1,664.33 | 94.37 | 4.46 ‡ | 600,843 | 708.66 | 252.19 | 1,412.97 | 221.44 |
| `pg19` / `native` | `mappings` | 1,547.26 | 384.68 | 3.57 ‡ | 646,304 | 709.10 | 252.19 | 1,369.25 | 178.99 |
| `pg19` / `native` | `scalars` | 1,577.35 | 312.88 | 3.01 ‡ | 633,975 | 709.22 | 252.62 | 1,375.48 | 202.60 |
| `pg19` / `native` | `stream_dicts` | 3,815.57 | 430.72 | 2.36 ‡ | 262,084 | 5.86 | 1.90 | — | — |
| `pg19` / `native` | `stream_polars` | 3,933.19 | 305.11 | 4.48 ‡ | 254,246 | 0.65 | 0.01 | — | — |
| `pg19` / `bridge` | `exec_dicts` | 2,026.38 | 147.93 | 1.94 ‡ | 493,491 | 898.86 | 309.87 | — | — |
| `pg19` / `bridge` | `stream_dicts` | 2,184.07 | 58.54 | 1.36 ‡ | 457,861 | 898.71 | 309.87 | — | — |
| `pg19` / `bridge` | `to_polars` | 4,026.68 | 439.93 | 2.22 ‡ | 248,343 | 910.61 | 309.87 | — | — |
| `neo4j` / `native` | `to_polars` | 3,399.85 | 2,179.32 | 0.79 | 294,131 | 83.76 | 0.00 | — | — |
| `neo4j` / `native` | `to_arrow` | 5,246.35 | 2,544.17 | 0.86 | 190,609 | 78.32 | 0.00 | — | — |
| `neo4j` / `native` | `exec_dicts` | 4,326.59 | 710.92 | 0.95 | 231,129 | 691.30 | 252.19 | 4,147.82 | 179.66 |
| `neo4j` / `native` | `stream_dicts` | 6,883.17 | 806.61 | 1.19 | 145,282 | 5.90 | 1.90 | — | — |
| `neo4j` / `native` | `stream_polars` | 7,026.68 | 1,028.34 | 1.00 | 142,315 | 0.67 | 0.01 | — | — |
| `neo4j` / `bridge` | `stream_dicts` | 21,772.70 | 319.98 | 0.97 | 45,929 | 3.44 | 1.96 | — | — |
| `neo4j` / `bridge` | `stream_polars` | 22,419.08 | 224.93 | 1.28 | 44,605 | 5.41 | 1.12 | — | — |
| `neo4j` / `bridge` | `exec_dicts` | 26,061.05 | 726.79 | 1.17 | 38,371 | 633.58 | 251.78 | — | — |
| `neo4j` / `bridge` | `to_polars` | 29,471.56 | 4,677.97 | 9.63 ⚠ | 33,931 | 658.58 | 252.64 | — | — |

### 100,000 Rows (`narrow` vs `wide` 32 columns)

| Engine / Lane | Shape | Path | Median (ms) | IQR (ms) | Load (1m) | Rows/s | Peak RSS Delta (MB) | `tracemalloc` peak (MB, Python allocs only) |
| :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `duckpgq` / `bridge` | `narrow` | `to_polars` | 12.46 | 0.31 | 1.08 | 8,026,971 | 15.78 | 0.01 |
| `duckpgq` / `bridge` | `narrow` | `stream_polars` | 19.22 | 0.57 | 1.08 | 5,203,374 | 15.01 | 0.01 |
| `duckpgq` / `bridge` | `narrow` | `stream_dicts` | 97.48 | 1.54 | 1.08 | 1,025,850 | 20.96 | 2.00 |
| `duckpgq` / `bridge` | `narrow` | `exec_dicts` | 259.45 | 0.48 | 1.10 | 385,432 | 84.73 | 30.52 |
| `duckpgq` / `bridge` | `wide` | `to_arrow` | 53.67 | 4.47 | 1.22 | 1,863,152 | 57.71 | 0.02 |
| `duckpgq` / `bridge` | `wide` | `to_polars` | 56.07 | 1.83 | 1.22 | 1,783,479 | 69.77 | 0.03 |
| `duckpgq` / `bridge` | `wide` | `stream_polars` | 61.55 | 7.09 | 1.24 | 1,624,817 | 52.07 | 0.07 |
| `duckpgq` / `bridge` | `wide` | `exec_dicts` | 2,955.53 | 13.89 | 1.21 | 33,835 | 440.56 | 183.27 |
| `pg19` / `native` | `narrow` | `to_arrow` | 130.57 | 9.91 | 5.50 ⚠ | 765,897 | 2.46 | 0.00 |
| `pg19` / `native` | `narrow` | `to_polars` | 132.17 | 7.97 | 5.14 ⚠ | 756,629 | 2.45 | 0.00 |
| `pg19` / `native` | `narrow` | `exec_dicts` | 178.65 | 3.68 | 6.22 ⚠ | 559,747 | 63.59 | 25.18 |
| `pg19` / `native` | `narrow` | `stream_polars` | 337.64 | 37.66 | 5.50 ⚠ | 296,175 | 0.69 | 0.01 |
| `pg19` / `native` | `wide` | `to_polars` | 1,290.55 | 74.45 | 2.18 | 77,486 | 114.01 | 0.01 |
| `pg19` / `native` | `wide` | `stream_polars` | 1,495.38 | 99.34 | 2.64 | 66,873 | 7.86 | 0.01 |
| `pg19` / `native` | `wide` | `exec_dicts` | 2,299.78 | 508.21 | 3.26 | 43,483 | 502.08 | 155.14 |
| `pg19` / `bridge` | `wide` | `exec_dicts` | 1,579.95 | 183.95 | 1.50 | 63,293 | 515.22 | 181.75 |
| `pg19` / `bridge` | `wide` | `to_polars` | 4,528.84 | 1,658.40 | 2.05 | 22,081 | 554.09 | 181.80 |
| `neo4j` / `native` | `narrow` | `to_arrow` | 267.85 | 1.98 | 0.64 | 373,347 | 7.80 | 0.00 |
| `neo4j` / `native` | `narrow` | `exec_dicts` | 451.50 | 28.62 | 0.70 | 221,484 | 63.58 | 25.17 |
| `neo4j` / `native` | `narrow` | `stream_polars` | 641.20 | 61.84 | 0.70 | 155,958 | 0.69 | 0.01 |
| `neo4j` / `bridge` | `narrow` | `exec_dicts` | 2,565.75 | 106.98 | 0.83 | 38,975 | 61.52 | 25.19 |
| `neo4j` / `native` | `wide` | `to_polars` | 3,536.73 | 1,514.40 | 0.69 | 28,275 | 132.68 | 0.01 |
| `neo4j` / `native` | `wide` | `exec_dicts` | 3,785.84 | 643.13 | 1.17 | 26,414 | 484.84 | 155.03 |
| `neo4j` / `native` | `wide` | `stream_polars` | 4,059.43 | 839.00 | 0.84 | 24,634 | 7.59 | 0.01 |
| `neo4j` / `bridge` | `wide` | `stream_dicts` | 7,424.84 | 35.62 | 1.36 | 13,468 | 29.36 | 12.34 |
| `neo4j` / `bridge` | `wide` | `exec_dicts` | 9,058.13 | 164.66 | 2.40 | 11,040 | 409.23 | 155.05 |
| `neo4j` / `bridge` | `wide` | `to_polars` | 12,182.88 | 256.87 | 1.05 | 8,208 | 433.21 | 155.06 |

### 1,000 Rows (`narrow`, including `memgraph` and `falkordb`)

| Engine / Lane | `exec_dicts` (ms) | `stream_dicts` (ms) | `to_arrow` (ms) | `to_polars` (ms) | `rel_hydrate` On / Off (ms) | Load (1m) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `duckpgq` / `bridge` | 4.82 | 10.29 | 2.64 | 2.63 | 21.98 / 20.96 | 1.03–1.11 |
| `pg19` / `native` | 8.28 | 14.72 | 9.47 | 10.21 | 33.87 / 35.40 | 6.76–7.00 ⚠ |
| `pg19` / `bridge` | 12.33 | 16.83 | 20.69 | 20.06 | 35.27 / 28.41 | 1.80–2.98 |
| `neo4j` / `native` | 13.68 | 10.89 | 12.21 | 9.48 | 52.58 / 25.01 | 0.55–0.81 |
| `neo4j` / `bridge` | 29.96 | 39.00 | 40.18 | 26.85 | 45.89 / 45.17 | 0.69–0.81 |
| `memgraph` / `native` | 12.44 | 11.45 | 12.91 | 15.09 | 58.78 / 22.68 † | 1.16–1.23 |
| `memgraph` / `bridge` | 40.25 | 32.70 | 32.42 | 28.83 | 46.20 / 45.05 | 1.15–1.18 |
| `falkordb` / `native` | 7.92 | 8.53 | 7.69 | 7.63 | 26.28 / 26.03 | 1.10–1.11 |
| `falkordb` / `bridge` | 25.80 | 26.90 | 29.67 | 19.84 | 56.85 / 54.04 | 0.99–1.08 |

`†` = IQR larger than the median. The memgraph native `rel_hydrate` medians are 58.78 ms (On) and 22.68 ms (Off) but their IQRs are 96.56 ms and 98.08 ms, so the apparent 2.6x gap is not a stable signal.

## Nested Results (Nodes/Relationships + Lists/Maps) & Typed Model Hydration

On Cypher engines (`neo4j`, `memgraph`, `falkordb`), `nested` returns `(n, r, m, tags, meta)` (`GraphNode`, `GraphRelationship`, list, and nested map literal). On SQL/PGQ (`pg19`) and `duckpgq`, `GRAPH_TABLE` returns flat traversal columns plus array and JSON/map columns (`src_id`, `dst_id`, `weight`, `tags`, `meta`). The `Rows` column gives the row count for each cell (the `neo4j` nested capture used 10,000 rows; `pg19` and `duckpgq` used 100,000).

| Engine / Lane | Rows | Path | Median (ms) | IQR (ms) | Load (1m) | Rows/s | Peak RSS Delta (MB) | `tracemalloc` peak (MB, Python allocs only) | Unreleased RSS (MB) |
| :--- | ---: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `neo4j` / `native` | 10,000 | `exec_dicts` | 847.32 | 305.27 | 0.57 | 11,802 | 282.57 | 92.58 | 197.97 |
| `neo4j` / `native` | 10,000 | `stream_polars` | 725.64 | 14.69 | 0.79 | 13,781 | 21.89 | 0.01 | 21.89 |
| `neo4j` / `native` | 10,000 | `to_arrow` | 909.82 | 42.10 | 0.73 | 10,991 | 63.68 | 0.00 | 49.36 |
| `neo4j` / `native` | 10,000 | `from_graph_node_idmap_on` | 783.19 | 16.40 | 0.67 | 12,768 | 135.15 | 52.33 | 98.55 |
| `neo4j` / `native` | 10,000 | `from_graph_node_idmap_off` | 768.80 | 37.09 | 0.96 | 13,007 | 133.44 | 51.49 | 133.44 |
| `neo4j` / `bridge` | 10,000 | `exec_dicts` | 3,290.23 | 15.83 | 1.04 | 3,039 | 233.36 | 89.75 | 133.59 |
| `neo4j` / `bridge` | 10,000 | `to_polars` | 3,756.19 | 71.80 | 1.18 | 2,662 | 272.23 | 96.01 | 169.80 |
| `neo4j` / `bridge` | 10,000 | `from_graph_node_idmap_on` | 1,971.75 | 18.70 | 1.14 | 5,072 | 146.39 | 64.67 | 90.72 |
| `neo4j` / `bridge` | 10,000 | `from_graph_node_idmap_off` | 1,984.82 | 8.91 | 1.31 | 5,038 | 144.48 | 63.83 | 130.88 |
| `pg19` / `native` | 100,000 | `to_polars` | 857.03 | 31.57 | 1.87 | 116,682 | 45.78 | 0.01 | 33.77 |
| `pg19` / `native` | 100,000 | `stream_polars` | 1,437.43 | 41.95 | 2.10 | 69,568 | 3.90 | 0.01 | 2.33 |
| `pg19` / `native` | 100,000 | `exec_dicts` | 1,499.61 | 326.19 | 2.29 | 66,684 | 445.88 | 139.21 | 247.35 |
| `pg19` / `bridge` | 100,000 | `exec_dicts` | 1,991.16 | 392.77 | 1.61 | 50,222 | 457.58 | 146.49 | 241.46 |
| `pg19` / `bridge` | 100,000 | `to_polars` | 3,598.63 | 486.95 | 1.53 | 27,788 | 508.11 | 152.58 | 288.79 |
| `duckpgq` / `bridge` | 100,000 | `to_arrow` | 59.42 | 0.47 | 1.36 | 1,682,867 | 88.85 | 0.01 | 79.49 |
| `duckpgq` / `bridge` | 100,000 | `to_polars` | 65.16 | 2.53 | 1.36 | 1,534,710 | 90.62 | 0.02 | 90.62 |
| `duckpgq` / `bridge` | 100,000 | `stream_polars` | 77.86 | 2.62 | 1.36 | 1,284,287 | 95.89 | 0.03 | 94.18 |
| `duckpgq` / `bridge` | 100,000 | `exec_dicts` | 1,398.31 | 9.18 | 1.67 | 71,515 | 508.41 | 168.19 | 224.25 |

### Relationship Hydration (`100,000` `ZzB640Target` models, `enable_identity_map` On vs Off)

`Median` is the full `RelationshipManager.filter()` window (query execution + hydration); `session.get()` is sampled outside the timed window.

| Engine / Lane | Identity Map | Median (ms) | IQR (ms) | Load (1m) | CPU (ms) | Rows/s | Peak RSS Delta (MB) | Unreleased RSS (MB) | `tracemalloc` peak (MB, Python allocs only) | `session.get()` (ns) |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `duckpgq` / `bridge` | `True` | 2,206.23 | 5.22 | 1.08 | 2,201.80 | 45,326 | 231.16 | 131.55 | 118.19 | 621.6 |
| `duckpgq` / `bridge` | `False` | 2,035.66 | 4.54 | 1.05 | 2,031.58 | 49,124 | 213.57 | 213.57 | 109.80 | 329.5 |
| `pg19` / `native` | `True` | 2,092.59 | 39.63 | 5.14 ⚠ | 1,881.10 | 47,788 | 276.88 | 139.75 | 118.19 | 619.6 |
| `pg19` / `native` | `False` | 2,287.44 | 1,116.59 | 4.04 ⚠ | 1,899.38 | 43,717 | 260.19 | 238.60 | 109.80 | 476.8 |
| `pg19` / `bridge` | `True` | 2,204.38 | 63.48 | 2.10 | 1,887.96 | 45,364 | 269.79 | 124.85 | 117.82 | 641.9 |
| `pg19` / `bridge` | `False` | 1,944.20 | 19.51 | 2.01 | 1,663.55 | 51,435 | 253.04 | 207.63 | 109.43 | 338.3 |
| `neo4j` / `native` | `True` | 2,262.36 | 110.37 | 0.54 | 1,865.70 | 44,202 | 259.42 | 139.72 | 118.19 | 633.8 |
| `neo4j` / `native` | `False` | 2,002.63 | 147.07 | 0.84 | 1,654.93 | 49,934 | 242.84 | 238.62 | 109.80 | 329.2 |
| `neo4j` / `bridge` | `True` | 4,811.27 | 66.15 | 1.14 | 4,135.08 | 20,785 | 268.25 | 123.46 | 118.19 | 654.7 |
| `neo4j` / `bridge` | `False` | 4,695.81 | 37.27 | 1.21 | 3,962.42 | 21,296 | 251.39 | 221.50 | 109.80 | 328.4 |

## Reproduce

The five captures were merged by hand into `metadata.captured_runs` in the raw JSON; the harness records each invocation in `metadata.argv` but does not write `captured_runs` itself. Their settings were:

```bash
just bench-results --engines pg19 \
  --rows 1000,100000,1000000 --shapes narrow,wide,nested
just bench-results --engines neo4j \
  --rows 1000,100000,1000000 --shapes narrow,wide
just bench-results --engines neo4j \
  --rows 1000,10000 --shapes nested
just bench-results --engines memgraph,falkordb \
  --rows 1000 --shapes narrow,wide,nested
just bench-results --engines duckpgq \
  --rows 1000,100000,1000000 --shapes narrow,wide,nested
```

Each used the defaults (`--rounds 5 --warmup 1 --fetch-size 4000`) and the default noise-control wait; the `pg19` run waited `129.6 s` for a background `cargo`/`rustc` build and then started at load `10.63`. The raw captures were merged into `benchmarks/result_paths_results.json`; because `--output` defaults to that same path, a fresh default run overwrites the merged file, so pass `--output` to keep it.

```bash
# Quick verification run (500 and 2,000 rows, narrow + nested, Neo4j + PG19 + DuckPGQ)
just bench-results --quick

# Full 1k / 100k / 1M run on the default engines (neo4j, pg19, duckpgq)
just bench-results

# Custom engines, row counts, and shapes
just bench-results --engines memgraph,falkordb --rows 1000 --shapes narrow,wide,nested

# Skip the background-build wait when no compile is running
just bench-results --quick --no-wait-builds

# Delete every zz_b640_ fixture (normal runs only delete their own suffix); never run while another run is active
just bench-results --cleanup-stale                  # all engines
just bench-results --cleanup-stale --engines pg19
```

Every run uses a per-run fixture suffix (`metadata.run_id` / `metadata.fixture_prefix` in the raw JSON) so normal cleanup never touches another run's data. The `zz_b640_` namespace is reserved for this harness. A worker cell that hangs is killed after `--worker-timeout` seconds and recorded with `status="timeout"`; the ping and seed phases are not covered by that timeout. Inapplicable cells are recorded as `status="unsupported"` with the reason instead of being dropped.
