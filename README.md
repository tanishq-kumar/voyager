# Voyager OGM

**Multi-Dialect Object-Graph Mapper (OGM) and Query Compiler**

[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/tanishq-kumar/voyager?color=orange&label=Release)](https://github.com/tanishq-kumar/voyager/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)
[![Standards](https://img.shields.io/badge/Standards-openCypher%20%7C%20SQL%3A2023%20PGQ%20%7C%20ISO%20GQL-green.svg)](https://www.iso.org/standard/76120.html)

---

## Installation

Pick the package that matches what you are building:

| I want to... | Package | Install |
| :--- | :--- | :--- |
| Use Voyager from Python (query builder, OGM, Arrow/Polars, database bridges) | [`voyager-ogm` on PyPI](https://pypi.org/project/voyager-ogm/) | `pip install voyager-ogm` |
| Compile queries in Rust (openCypher, ISO GQL, SQL:2023 PGQ) | [`voyager-ogm` on crates.io](https://crates.io/crates/voyager-ogm) | `cargo add voyager-ogm` |
| Use native Bolt, PostgreSQL, and Redis drivers from Rust | [`voyager-drivers` on crates.io](https://crates.io/crates/voyager-drivers) | `cargo add voyager-drivers` |
| Compile and validate Query Specs and check connections with the `voyager` CLI | [`voyager-cli` on crates.io](https://crates.io/crates/voyager-cli) | `cargo install voyager-cli` |

> [!IMPORTANT]
> **Pre-1.0: minor releases may contain breaking changes.** Until 1.0.0, a new minor version (for example 0.5 → 0.6) can change the API, while patch releases (0.5.x) only fix bugs. Pin to a minor version and read the [CHANGELOG](CHANGELOG.md) before upgrading:
>
> - Python: `pip install "voyager-ogm>=0.6,<0.7"` (or `voyager-ogm~=0.6.0` in `pyproject.toml` / `requirements.txt`).
> - Rust: `voyager-ogm = "0.6"` in `Cargo.toml` already stays on 0.6.x; Cargo never upgrades it to 0.7 on its own.

### Python

[![PyPI](https://img.shields.io/pypi/v/voyager-ogm.svg?label=PyPI)](https://pypi.org/project/voyager-ogm/)
[![PyPI - Python Versions](https://img.shields.io/pypi/pyversions/voyager-ogm.svg)](https://pypi.org/project/voyager-ogm/)

With pip:

```bash
pip install voyager-ogm
```

In a uv project (adds it to `pyproject.toml`):

```bash
uv add voyager-ogm
```

Into an existing virtual environment with uv:

```bash
uv pip install voyager-ogm
```

A base install pulls in only `polars` and `pyarrow` (`tzdata` is added on Windows). Prebuilt wheels are available for **Python 3.11 through 3.14** on:

- **Linux**: `manylinux_2_28` on x86_64 and aarch64
- **macOS**: x86_64 and arm64
- **Windows**: x86_64

The wheels are abi3 (`cp311-abi3`), so one wheel per platform covers every supported Python version.

#### Optional extras

Some integrations live behind extras so the base install stays small:

| Extra | Adds | What it enables | Install |
| :--- | :--- | :--- | :--- |
| `neo4j` | `neo4j` | Bolt bridge to Neo4j and Memgraph (`bolt://`, `neo4j://`) | `pip install "voyager-ogm[neo4j]"` |
| `age` | `psycopg[binary]` | PostgreSQL and Apache AGE bridge (`postgresql://`, `age://`) | `pip install "voyager-ogm[age]"` |
| `duckdb` | `duckdb` | Embedded DuckDB / DuckPGQ bridge (`duckdb://`) | `pip install "voyager-ogm[duckdb]"` |
| `relate` | `relate-db` | Embedded Relate bridge (`relate://`, `relatedb://`) | `pip install "voyager-ogm[relate]"` |
| `sqlalchemy` | `sqlalchemy` | SQLAlchemy interop and SQLAlchemy-backed query compilation (`HybridSession`) | `pip install "voyager-ogm[sqlalchemy]"` |
| `analytics` | `networkx` | NetworkX graph export via `to_networkx()` | `pip install "voyager-ogm[analytics]"` |
| `notebook` | `marimo`, `anywidget`, `traitlets` | Interactive `show()` / `explore()` viewer widget in Marimo and Jupyter/VS Code notebooks | `pip install "voyager-ogm[notebook]"` |
| `cli` | `voyager-cli` (same version as `voyager-ogm`) | The `voyager` command (with the short `voy` alias in release archives) | `pip install "voyager-ogm[cli]"` |

In a uv project, swap `pip install` for `uv add` (or use `uv pip install` for an existing environment). Combine extras in one command, with pip:

```bash
pip install "voyager-ogm[neo4j,sqlalchemy]"
```

or with uv:

```bash
uv add "voyager-ogm[neo4j,sqlalchemy]"
```

> The `duckdb` and `age` extras install their drivers on every supported Python version, including 3.14. The FalkorDB/Redis bridge uses the `falkordb` package, which has no extra: `pip install falkordb`.

#### Pre-releases

Pre-releases (`X.Y.ZaN`) are published to [TestPyPI](https://test.pypi.org/project/voyager-ogm/), not PyPI. Install one with PyPI as the fallback index for the dependencies, with pip:

```bash
pip install --pre -i https://test.pypi.org/simple/ --extra-index-url https://pypi.org/simple/ voyager-ogm
```

or with uv:

```bash
uv pip install --prerelease allow --index https://test.pypi.org/simple/ --default-index https://pypi.org/simple/ --index-strategy unsafe-best-match voyager-ogm
```

The Rust crates publish pre-releases to crates.io. Cargo never selects them for a plain `voyager-ogm = "0.6"` requirement, so pin the exact version to try one, e.g. `cargo add voyager-ogm@=0.6.0-alpha.1`.

### Rust

All three crates require **Rust 1.98.0** or newer (the workspace `rust-version`).

#### `voyager-ogm`: query compiler

[![crates.io](https://img.shields.io/crates/v/voyager-ogm.svg)](https://crates.io/crates/voyager-ogm)
[![docs.rs](https://img.shields.io/docsrs/voyager-ogm.svg)](https://docs.rs/voyager-ogm)

```bash
cargo add voyager-ogm
```

The default feature is `serde`:

| Feature | Default | Enables |
| :--- | :--- | :--- |
| `serde` | yes | `serde` / `serde_json` derives, Query Spec (`spec`), Schema IR (`schema_ir`), and AST serialization |
| `migrations` | no | Versioned schema migrations engine, `voyager.sum` checksums (`sha2`), and drift/lint helpers |
| `config` | no | Project configuration discovery and serialization (`voyager.toml`, `.voyager.local.toml`, `pyproject.toml`), `.env` parsing, and `schema_command` trust |
| `arrow` | no | Apache Arrow bridge (`arrow-array`, `arrow-schema`) |

For a minimal core build without `serde`:

```bash
cargo add voyager-ogm --no-default-features
```

#### `voyager-drivers`: native drivers

[![crates.io](https://img.shields.io/crates/v/voyager-drivers.svg)](https://crates.io/crates/voyager-drivers)
[![docs.rs](https://img.shields.io/docsrs/voyager-drivers.svg)](https://docs.rs/voyager-drivers)

```bash
cargo add voyager-drivers
```

The default features are `bolt`, `postgres`, `redis`, `arrow`, and `tls`:

| Feature | Default | Enables |
| :--- | :--- | :--- |
| `bolt` | yes | Bolt client (Neo4j, Memgraph) |
| `postgres` | yes | PostgreSQL wire client (Apache AGE, PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)) |
| `redis` | yes | Redis RESP2/RESP3 client (FalkorDB) |
| `arrow` | yes | Arrow result batches (`rows_to_record_batch`) |
| `tls` | yes | TLS via rustls for Bolt (`bolt+s`/`neo4j+s`/`memgraph+s`), Redis (`rediss`/`falkordbs`) and PostgreSQL/AGE (`sslmode`) |
| `testkit` | no | Mock engine and `BoltStubServer` for tests |

For example, a Bolt-only build:

```bash
cargo add voyager-drivers --no-default-features --features bolt
```

A URI or client that targets a protocol whose feature is disabled returns a `NetError` naming the missing feature. The `testkit` feature is opt-in and intended for tests.

#### `voyager-cli`: the `voyager` command

[![crates.io](https://img.shields.io/crates/v/voyager-cli.svg)](https://crates.io/crates/voyager-cli)

```bash
cargo install voyager-cli
```

Check the installed version:

```bash
voyager --version
```

Prebuilt binaries for Linux, macOS and Windows are attached to each GitHub
Release; those archives also include the short alias `voy`. See the
[CLI README](crates/voyager-cli/README.md#install) for every install option.

The CLI compiles and validates Query Spec v1 JSON documents. `compile`, `validate`
and `fmt` take Query Spec JSON; `exec`, `explain` and `shell` run raw query text
(`exec` and `explain` also accept a Query Spec or `compile --format json` output).
`compile`, `exec` and `explain` accept `--engine <ENGINE>` (`postgres_pgq`,
`duck_pgq`, `age`, `neo4j_community`, `neo4j_enterprise`, `memgraph`, `falkordb`)
for engine-specific compile guards; `exec` and `explain` detect Memgraph or
FalkorDB from the Bolt/Redis handshake when `--engine` is omitted, and still
detect the version from the connection when `--engine falkordb` is given
without `--engine-version`, passing the detected server version to
version-gated FalkorDB guards. `--engine-version <x.y.z>` supplies an explicit
server version for version-gated guards in `MAJOR.MINOR.PATCH` ASCII digits with
an optional leading `v` (requires `--engine`; an invalid format exits `2`),
including offline `compile --engine falkordb --engine-version 6.0.4`. It is
accepted with any `--engine` and ignored by guards that do not depend on a
server version.
Compile a document from a file or stdin:

```bash
voyager compile query.spec.json --dialect iso_gql
cat query.spec.json | voyager compile - --dialect sql_pgq --format json
```

`--format text` (the default) prints only the statement to stdout and puts
parameters behind `--show-params` on stderr. `--format json` prints
`{"statement", "parameters", "columns", "warnings"}`; warnings are objects and
JSON mode never prints warnings to stderr. `--dialect` accepts a
comma-separated list: text output prints one `-- [<dialect>]` section per
dialect, and JSON output keys the results by canonical dialect name. Dialects
are `cypher`, `cypher_25`, `falkordb`, `age`, `iso_gql`, `sql_pgq` and `duck_pgq`.

Omitting the input reads piped stdin; a terminal with no input or empty piped
input exits `2`.

Format a document in place, check formatting, or look up diagnostics offline:

```bash
voyager fmt query.spec.json
voyager fmt query.spec.json --check
voyager errors
voyager errors FMT_CHECK_FAILED
voyager completions bash
```

Validate a document without emitting a statement:

```bash
voyager validate query.spec.json
```

Validation is silent on success. On failure it prints
`error: validate: <json-pointer>: <message> (<ERROR_CODE>)` to stderr and exits
`1`, so it works as a CI gate.

Run a raw query, a Query Spec document, or `compile --format json` output against
a profile and stream rows back:

```bash
voyager exec -p local 'MATCH (p:Person) RETURN p.name'
cat query.cypher | voyager exec - -p local
voyager exec -p local --spec query.spec.json
voyager compile query.spec.json --format json | voyager exec --compiled - -p local
voyager explain -p local --analyze 'MATCH (p:Person) RETURN p.name'
```

`exec` and `explain` accept the same connection flags as `doctor`, treat a
positional `-` exactly like `--file -` (read the statement from stdin), and
stream a table, JSON, JSONL, or CSV; `exec -o <FILE>` writes that output through
the same atomic writer as `fmt`.

`doctor` reports build facts, or checks a live connection:

```bash
voyager doctor
voyager doctor --uri bolt://localhost:7687 --username neo4j --password-env NEO4J_PASSWORD
voyager doctor --uri age://postgres:secret@localhost:5455/voyager_graph
voyager doctor --uri redis://localhost:6379
voyager doctor --uri duckdb:///path/to/local.duckdb
```

Without `--uri` it reports the CLI and engine versions, the driver protocol
features compiled into the binary, and the supported dialects. With `--uri` it
connects through `voyager-drivers`, pings the server, and reports the server
product (`engine`), the stable wire label (`protocol`), the negotiated detail
(`protocol_detail`), server version, matching dialect and ping round-trip
latency. An embedded DuckDB URI is not opened by the CLI or pinged; `doctor`
reports the embedded engine, the endpoint as the database path (or `:memory:`),
that the database was not opened, `latency_ms: null`, and the coded
`DUCKPGQ_DDL_NOT_TRANSACTIONAL` warning. Passwords come from `--password-env`
or the URI userinfo, never from the command line.

`introspect` prints a live database's graph schema (Neo4j, Memgraph, FalkorDB
and PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) property graphs) as text, or with `--format json` in the shape
of `export_schema`:

```bash
voyager introspect --uri bolt://localhost:7688 --format json
```

Create and inspect project configuration, approve a trustworthy schema command,
and manage schema migrations:

```bash
voyager init --dialect falkordb
mkdir -p migrations
voyager config show --format json
voyager trust --yes
voyager migrate status --profile local
voyager migrate plan --dialect cypher --dir migrations --to head
voyager migrate apply --profile local --dry-run
voyager migrate downgrade --profile local --to base --yes
```

`init` names the project after the target directory (including `--dir .`) and
validates `--dialect` before writing. `trust`, `migrate downgrade`, `migrate
unlock --force` and `migrate progress clear` ask for confirmation; pass `--yes`
in scripts, and answering no exits `0` without changing anything. See the
[CLI README](crates/voyager-cli/README.md#project-configuration-and-voyager-trust)
for the trust rules and the full command reference.

Exit codes are `0` for success, `1` for an invalid spec, schema, rejected
compilation, failed `fmt`/migration check, or internal compiler error, `2` for a
usage or configuration error (including missing or empty input, missing URIs,
unknown dialects or profiles, missing credentials, an unknown diagnostic code,
and `NON_INTERACTIVE_PROMPT`), `3` for a connection, authentication, timeout,
execution, lock, or guardrail failure, `4` for an input/output or path error,
`5` for an unsupported dialect, engine, or feature, and `130` for Ctrl-C. Every
subcommand lists them in `--help`.

For local development setup (building the Python extension from source, test databases, and contribution guidelines), see [**CONTRIBUTING.md**](https://github.com/tanishq-kumar/voyager/blob/main/CONTRIBUTING.md).

---

## Key Features

### 1. Multi-Dialect Query Compilation

Define models with Python type annotations and build queries once. Voyager compiles the abstract syntax tree (AST) into the exact dialect required by your database:

- **openCypher**: Neo4j, Memgraph, FalkorDB, AWS Neptune.
- **SQL:2023 PGQ (`GRAPH_TABLE`)**: DuckPGQ (the DuckDB extension) is the generally available SQL/PGQ target Voyager supports today; other databases such as Oracle Database 23ai ship SQL/PGQ (`GRAPH_TABLE`) but are not Voyager targets yet. PostgreSQL SQL/PGQ (`sql_pgq`) stays experimental and is tested against a PostgreSQL 19 Beta 1-3 build; no released PostgreSQL version has SQL/PGQ (it was reverted before PostgreSQL 19 GA and removed from master, and the PostgreSQL 20 development branch has no SQL/PGQ grammar).
- **ISO GQL (ISO/IEC 39075:2024)**: The official international graph query standard.

**Example:** [Multi-dialect compilation](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/08_multi_dialect_compilation.py) and [enterprise dialects & multi-label DDL](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/09_enterprise_dialects.py).

```python
from voyager_ogm import Field, Mapped, Node, Relationship, Query, node, relationship


@node(label="Person")
class Person(Node):
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    city: Mapped[str] = Field(default="London")


@relationship(type_name="WORKS_AT")
class WorksAt(Relationship):
    since: Mapped[int] = Field(default=2024)


@node(label="Company")
class Company(Node):
    name: Mapped[str] = Field()


p = Person.alias("p")
c = Company.alias("c")
w = WorksAt.alias("w")

query = (
    Query.match(p)
    .to(w)
    .node(c)
    .where(p.age >= 21, c.name == "Acme Corp")
    .return_(p.name, p.age, company_name=c.name)
    .order_by(p.name)
    .limit(10)
)

# 1. Compile to openCypher (Neo4j, Memgraph, FalkorDB)
cypher = query.compile("cypher")
print(cypher.statement)
# MATCH (p:Person)-[w:WORKS_AT]->(c:Company {name: $__v0}) WHERE p.age >= $__v1 RETURN p.name, p.age, c.name AS company_name ORDER BY p.name ASC LIMIT 10
# Parameters: $__v0 = 'Acme Corp', $__v1 = 21

# 2. Compile to SQL:2023 PGQ (DuckDB DuckPGQ; PostgreSQL SQL/PGQ experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)
pgq = query.compile("sql_pgq", graph_name="corp_graph")
print(pgq.statement)

# 3. Compile to ISO GQL
gql = query.compile("iso_gql")
print(gql.statement)
```

### 2. Zero-Copy Apache Arrow & Polars Streaming

Traditional Python OGMs instantiate thousands of Python objects when fetching query results, creating a major serialization bottleneck. Voyager uses the **Apache Arrow C Data Interface** (`__arrow_c_stream__`) to convert graph database records directly into **Polars DataFrames** at memory speed without Python serialization overhead.

**Example:** [Zero-copy Polars & Arrow streaming](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/21_data_science_polars_streaming.py).

```python
import polars as pl
from voyager_ogm._voyager_rs import generate_synthetic_stream
from voyager_ogm.streaming import to_polars

# Stream query records directly into Polars in milliseconds
stream = generate_synthetic_stream(100_000)
df = to_polars(stream)

# Run analytical queries with zero object materialization overhead
stats = (
    df.lazy()
    .filter(pl.col("active"))
    .group_by("label")
    .agg(
        pl.len().alias("total_nodes"),
        pl.col("age").mean().alias("avg_age"),
    )
    .collect()
)
print(stats)
```

### 3. Rule-Based Query Optimizer

Before queries are emitted to the database, Voyager runs optimization passes over the AST:

- **Constant Folding**: Pre-computes arithmetic and static sub-expressions at compile time in Rust, even when combined with dynamic variables. The database engine never re-evaluates static formulas across millions of graph records.
- **Anonymous Single-Hop Unrolling**: Emits an anonymous `*1..1` relationship pattern as a plain single hop, which matches the same relationships and lets engines that reject or slow down bounded quantifiers plan a normal traversal. On Memgraph this can remove duplicate self-loop or repeated-edge rows, matching Neo4j's plain-hop rows; see the CHANGELOG.
- **Predicate Pushdown**: Automatically inlines filter conditions directly into the pattern match, allowing database engines to leverage node/relationship indexes instead of scanning full tables. It moves a node equality only into the `MATCH` clause that owns the `WHERE` and only for a variable bound by that `MATCH` and not bound by any earlier clause (a later `MATCH` that reuses an earlier name keeps its `WHERE`); it never moves a predicate into an earlier clause or across an `OPTIONAL MATCH`, and an earlier clause it cannot reason about (such as a `CALL { ... }` subquery) refuses the rewrite fail-closed.
- **Edge Property Pushdown**: Moves a single-hop relationship property equality with an inline non-null scalar literal from the `WHERE` clause into the edge pattern (`-[r:KNOWS {since: $__v0}]->`), so engines can use a relationship property index. It only moves into the `MATCH` clause that owns the `WHERE`; if the edge variable is bound by an earlier clause (including across an `OPTIONAL MATCH`) or an intervening clause cannot be reasoned about, the rewrite is refused. Variable-length edges, null/parameter/non-scalar values, duplicate property keys and comparisons other than `=` stay in `WHERE`. Apache AGE emits the equality in `WHERE` (its inline relationship maps use agtype containment), SQL/PGQ and DuckPGQ emit a qualified element-pattern `WHERE` equality, and Cypher, Cypher 25, FalkorDB and ISO GQL emit the inline edge map; the optimization report records the hoist on every dialect.
- **Subquery Predicate Pushdown**: Applies the same single-node equality pushdown inside eligible `EXISTS { ... }` and `COUNT { ... }` bodies, only for node variables bound in the body and inline non-null scalar literals. A body is eligible only when every name it binds or mentions is fresh for the whole statement: each such name must not be bound, projected, aliased or mentioned anywhere else in the statement (any earlier or later clause, any other subquery, any `UNION` branch). The rule collects all names in the statement once with an exhaustive walk and refuses any body that shares a name fail-closed; it does not reason about `WITH` projection scope. `OPTIONAL MATCH`, `UNION`, `WITH`, mutations, procedure/subquery calls, `CALL`/`COLLECT` bodies and non-grammar predicates leave the body unchanged.
- **Pass-through `WITH` Pushdown**: Moves a conjunction (`AND` only) of typed atoms from a pure pass-through `WITH` (`WITH a, b WHERE ...`, `WITH a AS a WHERE ...` or `WITH * WHERE ...`) into the immediately preceding non-optional `MATCH` so engines filter before the projection, but only when that target `MATCH` has no remaining `WHERE` of its own when this rule runs. The preceding Predicate Pushdown pass runs first, so an equality it already hoisted into an inline property map is allowed and the rule may add its own `WHERE` to that `MATCH` (`MATCH (p:Person) WHERE p.s = 'Bob' WITH p WHERE p.age > 30 ...` compiles to `MATCH (p:Person {s: $__v0}) WHERE p.age > $__v1 WITH p ...`); a target `WHERE` that is still present after that pass blocks the rewrite, and the rule never merges into an existing target `WHERE`. Every projection must be a bare variable forwarded under its own name (or exactly `WITH *`), and the `WITH` `WHERE` moves only if every conjunct is one of: `v.prop OP c` or `c OP v.prop` for `=`, `<>`, `<`, `<=`, `>`, `>=`; `v.prop IN [c1, c2, ...]` with a literal list; or `v:Label` on a node variable (a relationship variable never gets a label atom, though relationship property comparisons remain allowed). Here `v` is a node or relationship variable bound by a pattern element of the target `MATCH` itself (for `v:Label`, only a node variable; not a path variable, a variable-length relationship variable, one imported from an earlier `MATCH`/`UNWIND`/`WITH`, one returned by a `CALL { ... }`/`CALL (..) { ... }` subquery including a `UNION`/`UNION ALL` body, or one yielded by a procedure `CALL` (with or without `YIELD`)), and `c` is an inline scalar literal (int, float, string or bool); named `$name` parameters are never pushed. `OR`, `XOR`, `NOT`, string operators (`STARTS WITH`, `ENDS WITH`, `CONTAINS`), arithmetic, string concatenation, function calls, casts, list indexing/slicing, `CASE`, subqueries, comprehensions, map projections, `IS NULL`/`IS NOT NULL`, `NOT IN` and `IN` over a non-literal list keep the filter on the `WITH`. `DISTINCT`, aggregation, ordering, pagination, `LET`/`FILTER`, mutation, `UNWIND`, `LOAD CSV`, procedure calls, subqueries, another `WITH` or `RETURN` between the `MATCH` and `WITH`, any `OPTIONAL MATCH` earlier in the same query part, and any `CALL { ... }`/`CALL (..) { ... }` subquery (legacy or Cypher 25, including `UNION`/`UNION ALL` bodies) or procedure `CALL` (with or without `YIELD`) before the target `MATCH` in the same query part also keep the filter on the `WITH` (an `OPTIONAL MATCH` after the `WITH` does not block it).
- **Dead Clause Elimination**: Prunes unused query fragments and redundant traversals.

**Example:** [Compile-time constant folding & query optimizer](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/10_query_optimizer_constant_folding.py).

#### Optimization Example:

```python
# Query with a dynamic database property and a time formula:
# e.g., finding events exceeding a user's base quota plus a 7-day retention window
query = (
    Query.match(user)
    .to(action)
    .node(event)
    .where(
        user.city == "London",
        # Constant folding:
        event.duration_sec >= user.base_quota + (7 * 24 * 60 * 60),
    )
    .return_(user.name, event.type)
)

# Optimized query emitted to the database:
# MATCH (user:Person {city: $__v0})-[action:PERFORMED]->(event:Event) WHERE event.duration_sec >= (user.base_quota + $__v1) RETURN user.name, event.type
# Parameters: $__v0 = 'London', $__v1 = 604800  <-- 7 * 24 * 60 * 60 folded to 604800 at compile time
```

### 4. Complex Expressions & Graph Functions

Instead of limiting queries to flat equality checks (`p.age == 25`), Voyager's expression AST supports nested computations, arithmetic trees, string operations, and graph built-in functions:

**Example:** [Vector & full-text graph functions](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/12_vector_and_fulltext_search.py) and [expression spec interchange](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/16_spec_interchange.py).

```python
# Complex expressions in projections and filters:
from voyager_ogm import fn

query = (
    Query.match(p)
    .where(
        fn.to_lower(p.name).startswith("al"),
        p.salary * 1.15 + p.bonus > 100_000,
        fn.cardinality(p.tags) > 2,
    )
    .return_(
        full_name=p.first_name.concat(" ").concat(p.last_name),
        display_name=fn.coalesce(p.nickname, p.first_name),
    )
)
```

### 5. Real Database Transactions, In-Memory Identity Map & Unit of Work

Voyager separates **database transactions** from the **in-memory unit of work**:

- **Real Database Transactions**: `session.transaction()` (and `async with` on `AsyncSession`) begins a real database transaction on Neo4j/Memgraph (Bolt), Apache AGE/PostgreSQL, embedded DuckDB/DuckPGQ and embedded Relate. `execute`, `execute_to_polars`, `execute_to_arrow`, bulk plans and `flush()` are all routed through it; a clean exit commits, an exception rolls back and re-raises. Savepoints are real on Apache AGE/PostgreSQL and raise on Bolt, DuckDB and Relate. FalkorDB raises because Redis `MULTI`/`EXEC` cannot roll back, and FalkorDB over its 4.x Bolt listener raises `UNSUPPORTED_FEATURE` because Bolt `ROLLBACK` is not honoured; use auto-commit statements or the `redis://` URI semantics, which also have no rollback. On FalkorDB over Bolt the Python Bolt bridge never opens a Bolt transaction (even when configured with `memgraph://`, `engine="memgraph"` or `read_only=True`) and keeps auto-commit Bolt `RUN` frames on the empty-extra state: database, timeout, metadata, bookmarks and read mode are not forwarded. With `engine="memgraph"` or a `memgraph://` URI, Memgraph option validation still runs first, so per-call `bookmarks` and any `database` other than `memgraph` are rejected with `UNSUPPORTED_OPTION`; the accepted `timeout`, `tx_metadata` and read mode are then dropped. The async bridge enforces per-call `timeout` client-side (cancelling and discarding the vendor session and raising `TIMEOUT`), while the synchronous bridge emits `DRIVER_OPTION_IGNORED` for `timeout` and does not enforce it. Closing the Python Bolt bridge or session on a detected FalkorDB-over-Bolt server kills the vendor driver's pooled connections before the driver closes, so the 4.x listener receives no `GOODBYE` frame (the Rust driver skips `GOODBYE` on close in the same way).
- **Active Record Ergonomics**: Work with graph nodes and relationships as natural Python objects—read, update, and modify fields directly in your application code.
- **Data Mapper Cleanliness**: Instead of firing an immediate database query on every property modification, `session.unit_of_work()` tracks dirty fields in memory and flushes them in a single, minimal batched update.
- **Eager Relationship Loading (`selectinload`)**: Pass `selectinload(...)` options to `session.query(Model).options(...)` (sync or async) using relationship descriptors (`selectinload(Person.friends).selectinload(Person.employer)`) or dotted path strings (`selectinload("friends.employer")`), with optional `batch_size` chunking (default `1000`). Overlapping paths merge into a prefix tree and execute in `1 + E` queries across Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL 19 SQL/PGQ, DuckPGQ, and Relate, populating per-instance relationship caches so subsequent `.all()`, `.first()`, `.one()`, and `.with_edges()` calls perform zero extra I/O (including empty `[]` for parents with zero neighbors). Calling `.first()` keeps the parent query unchanged and eager-loads only the returned parent; `cardinality="one"` relationships raise `VoyagerError(code="SCHEMA_ERROR")` if more than one target matches. See **Identity map guarantees and non-guarantees** below for identity-map hydration, pending-edit preservation, disabled-map behaviour, and cache invalidation.

#### Identity map guarantees and non-guarantees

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

**Example:** [Real transactions, unit of work & identity map](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/18_transactions_and_identity_map.py).

#### Example:

```python
# Real database transaction: rolls back the CREATE on the server.
try:
    with session.transaction():
        session.execute("CREATE (:AuditLog {event: 'login'})")
        raise RuntimeError("abort")
except RuntimeError:
    pass

# In-memory unit of work: tracks identity-mapped entities and batches writes.
with session.unit_of_work():
    # 1. Fetch a person through session.query(Model) (hydrates into the identity map).
    alice = session.query(Person).where(Person.id == "alice_42").first()
    if alice is None:
        raise LookupError("Person alice_42 was not found")

    # 2. Modify properties directly (Active Record style)
    alice.city = "Cambridge"
    alice.role = "Lead Architect"

    # 3. Flush changes: the Unit of Work emits one minimal batched MERGE
    session.flush()
```

### 6. Interactive Graph Viewer

Voyager includes a built-in interactive graph viewer with force-directed physics, Cartesian dot grid, schema legend chips, and an inspector drawer.

```python
from voyager_ogm import explore, show

# In a Marimo notebook cell or VS Code interactive notebook (.ipynb):
show(query)  # or explore(records)
```

Explore the runnable interactive demos in the repository:

- [**Marimo GraphRAG Demo**](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/27_marimo_graphrag_demo.py) — Interactive dashboard with schema filters, neighborhood spotlights, and inspector drawer (`marimo run examples/python/27_marimo_graphrag_demo.py`).
- [**Jupyter & VS Code Notebook**](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/28_jupyter_vscode_graph_demo.ipynb) — Interactive `.ipynb` notebook demonstrating graph exploration directly within cell outputs.
- [**Query Path Visualizer**](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/26_query_path_visualization.py) — Visualizes multi-hop path traversals and graph pattern matching.

---

## Model Identity & Schema Registry

Models are registered under a module-qualified identity (`package.module.Model`), so two classes with the same name in different modules get separate schema entries. For node hydration, `Node.labels` returns the loaded `frozenset[str]` labels (with `Node.class_labels` returning the declared ordered `tuple[str, ...]` and `Node.storage_label` returning `class_labels[0]`). `SchemaRegistry.resolve_signature` binds a loaded label set to the model with the largest matching required signature and raises `AmbiguousModelError` on ties instead of relying on registration order (pass `model=...` to `session.hydrate(..., model=...)` or `session.query(..., model=...)` to override a tie). When looking up a bare class name or relationship type directly, `get_node` / `get_relationship` return the most recently registered match.

`Field(description="...")` and a model-level `__description__` record documentation on schema entities. They are metadata only: generated DDL and compiled queries are unchanged, and `NativeSchemaRegistry.to_json()` snapshots include a `description` key only where one was set (fields and models without one have no `description` key). A subclass does not inherit its parent's `__description__` (field descriptions travel with the inherited `Field` objects). `examples/python/13_schema_ddl_and_indexes.py` prints a snapshot showing both cases.

`export_schema([Person, Movie, ActedIn])` returns the declared models as a JSON-serialisable dict (labels, relationship types and endpoints, property types, flags, defaults, descriptions and `Field` value constraints), and `Person.to_json_schema()` emits a JSON Schema draft 2020-12 document for one model. `introspect_schema("bolt://localhost:7687")` reads the same structure from a live database (Neo4j, Memgraph, FalkorDB, PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) property graphs), so the two can be compared.

---

## Database Compatibility

Voyager is verified against 7 database backends:

| Database             | Dialect / Standard                                      | Connection / Transport   |
| :------------------- | :------------------------------------------------------ | :----------------------- |
| **Neo4j**            | openCypher / Cypher 25                                  | Bolt Protocol            |
| **Memgraph**         | openCypher                                              | Bolt Protocol            |
| **Apache AGE**       | Cypher-in-SQL                                           | PostgreSQL Wire Protocol |
| **DuckDB & DuckPGQ** | SQL:2023 PGQ (`GRAPH_TABLE`) — **generally available SQL/PGQ target Voyager supports today** | In-Memory / Arrow FFI    |
| **FalkorDB**         | openCypher                                              | Redis RESP / Bolt        |
| **PostgreSQL**       | Relational / Recursive SQL (14–19)<br>SQL:2023 PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) | PostgreSQL Wire Protocol |
| **Relate (embedded)**| openCypher                                              | In-process (`relate://`, `relatedb://`) |

Cypher compatibility per engine:

| Engine | Cypher it accepts | Voyager dialect |
| :--- | :--- | :--- |
| **Neo4j 2026.04+** | Cypher 25 by default on new 2026.02+ databases (callers on Cypher-5-default databases must prepend `CYPHER 25 `); `cypher_25` output needs 2026.04 or later | `cypher_25` (default `cypher` output also runs) |
| **Neo4j 5** | Cypher 5 | `cypher` |
| **Memgraph** | openCypher | `cypher` |
| **Apache AGE** | openCypher subset | `age` |
| **FalkorDB** | openCypher (`UNION` inside `CALL { ... }` fixed in 4.22.6+ on the 4.x line and in 6.x Rust-engine releases; 5.x and 7.x+ fail closed) | `cypher`, `cypher_25`, `falkordb` |

Memgraph shares the `cypher` dialect. Python `Query.compile(dialect, engine="memgraph")`, the CLI `--engine memgraph`, and `Session`/`AsyncSession` connected to Memgraph (which detect the server product automatically on sync/async execute, stream, columnar and transaction paths, including guarded-literal streams inside an active transaction) refuse literals outside Memgraph's accepted grammar with `UNSUPPORTED_FEATURE` at compile time, naming Memgraph and the literal kind. A zoned time literal (`time()`) is refused because Memgraph has no `time()` function; an offset-less `localtime()` literal is allowed only for `HH:MM:SS`, exactly 3 fractional digits, or exactly 6 fractional digits. A duration is checked against the exact text the emitter sends: an optional day component and ordered hour/minute/second components only, a fractional day not combinable with a time part, a fraction only on the last time component, and no year, month or week component (including zero-digit spellings such as `P0Y2D` or `P0Y0M1D`, checked after the emitter's all-zero `PT0S` rewrite); fractional day alone (`P1.5D`), fractional time with an integer day (`P1DT0.5H`), and all-zero `PT0S` spellings stay allowed. Ordinary queries without a guarded literal never probe the server product; native streams reuse their handshake metadata, async paths await detection before compiling, a probe failure is not latched and the next guarded query retries, and if the product is still unknown when a guarded literal must be sent compilation fails closed with `UNSUPPORTED_FEATURE` asking for an explicit `engine=` instead of sending. Engine-less `cypher` emission is unchanged.

FalkorDB shares the openCypher dialects. A `UNION` or `UNION ALL` anywhere inside a `CALL { ... }` subquery (including nested bodies and the Cypher 25 `CALL () { ... }` form) can crash the FalkorDB C engine on releases before the minimum fixed version **4.22.6** on the 4.x line. Fixed releases are `4.22.6 <= v < 5.0.0` on the 4.x line and `6.0.0 <= v < 7.0.0` (the Rust engine). Releases below 4.22.6 on the 4.x line or earlier lines are affected; `5.x`, `7.x` or later, and a missing, unparseable or otherwise unrecognized version all fail closed. With engine target `falkordb` (`Query.compile(..., engine="falkordb")`, Rust `CompileOptions::with_engine` or `SpecCompileOptions.engine`, Python `compile_query_from_spec(..., engine="falkordb")`, the CLI `--engine falkordb`, or a session/`exec`/`explain` that auto-detects FalkorDB), that shape is refused with `UNSUPPORTED_FEATURE` naming FalkorDB, the 4.22.6 minimum and how to override: pass a known fixed version through Rust `CompileOptions::with_engine_version` or `SpecCompileOptions.engine_version`, Python `Query.compile(..., engine_version=...)` or `compile_query_from_spec(..., engine_version=...)`, or the CLI `--engine-version` only if you have verified your server accepts this shape; there is no other override. Over Redis, the FalkorDB graph module version is read from the HELLO module entry or `MODULE LIST` (`name = "graph"`, packed `ver` `major*10000 + minor*100 + patch`, so `60004` is `6.0.4`) for every accepted FalkorDB URI form: `falkordb://`, `falkordbs://`, and the namespace-prefixed forms (`voyager:`, `voyager+native:`, `voyager+bridge:`, `voyager-drivers:`, `vn:`, `voy:`), decided from the parsed scheme rather than a raw string prefix. `ServerInfo.module_version` reports that dotted FalkorDB module version while `ServerInfo.version` keeps its previous Redis/Valkey server version (`"8.10.2"`). If the module version is unavailable (for example ACL-denied), it is unknown and the guard fails closed; over Bolt no reliable FalkorDB module version is available, so the 4.x compatibility agent reports no module version and the guard fails closed. `Session`/`AsyncSession` target FalkorDB when the URI scheme is `falkordb://`, `falkordbs://`, `falkor://`, `redis://`, `rediss://`, `valkey://` or `valkeys://` (including namespace-prefixed forms), the session dialect is `falkordb`/`falkor`, the server product is FalkorDB, or the server product is plain Redis/Valkey (treated as FalkorDB with an unknown version unless `module_version` is known); they parse Cypher-family dialects through the Rust dialect set (including `cypher_25`) and read the module version for each guarded statement (the Python bridge reads `MODULE LIST` on each guarded statement without caching, while the native client caches per physical connection and resets on reconnect). CLI `exec`/`explain` do the same on Bolt and Redis connections, including when `--engine falkordb` is given without `--engine-version`, and shell `:compile` uses the connected engine and module version like `exec --spec`; offline `voyager compile --engine falkordb` has no server version and refuses this shape unless `--engine-version` names a fixed release. On a connection that does not report a module version, pass an explicit `engine_version`/`--engine-version` only if you have verified the server, or use Redis where the module version is reported. The guard runs only on queries Voyager compiles (fluent/OGM `Query`, Query Spec through the Rust/Python APIs, and CLI `--spec`): raw statement strings passed to `Session.execute()`/`AsyncSession.execute()`/transactions/`NativeClient`, CLI raw/`--file`/`--compiled` input, and precompiled `CompiledQuery` objects are sent as written and are not AST-inspected. Other engines, shapes without a `UNION` inside a `CALL` body, and engine-less compilation remain byte-identical.

The `cypher` dialect keeps emitting the openCypher subset every engine accepts. `cypher_25` emits the Cypher 25 form of constructs that have one: label predicates use `IS LABELED`, linear `LetClause`/`FilterClause` statements emit native `LET var = expr` and `FILTER pred`, path modes emit `ACYCLIC`, `DIFFERENT RELATIONSHIPS` (`trail`), and bounded `REPEATABLE ELEMENTS` (`walk`, keeping the omission warning on unbounded patterns and `simple`), and the GQL function aliases Neo4j 2026.04 accepts (`path_length`, `collect_list`, `duration_between`, `ceiling`, `ln`, `percentile_cont`, `percentile_disc`, `stdev_samp`, `stdev_pop`, `lower`, `upper`, `char_length`, `character_length`, plus `local_datetime`/`local_time`/`zoned_datetime`/`zoned_time` when called with arguments) keep their GQL spelling. Zero-argument calls to `local_datetime()`, `local_time()`, `zoned_datetime()`, and `zoned_time()` are rewritten to `localdatetime()`, `localtime()`, `datetime()`, and `time()` because Neo4j 2026.04 defines only 1- and 2-argument overloads for the GQL names, and `cardinality` is rewritten to `size` (Neo4j added `cardinality()` in 2026.07). Emitted `cypher_25` statements assume a Cypher-25-default database (new Neo4j 2026.02+ databases) and need Neo4j 2026.04 or later (`IS LABELED`); callers running against Cypher-5-default databases (such as Neo4j 2025.06–2026.01 or upgraded 2026.02+ instances) must prepend `CYPHER 25 `. GQL function aliases that openCypher lacks (`ceiling`, `ln`, `local_time`, `local_datetime`, `zoned_time`, `zoned_datetime`, `duration_between`, `collect_list`, `percentile_cont`, `percentile_disc`, `stdev_samp`, `stdev_pop`) are rejected on `cypher` with `UNSUPPORTED_FEATURE` and a hint to compile with `cypher_25`.

> **SQL/PGQ target availability:** DuckPGQ (the DuckDB extension) is the generally available SQL/PGQ target Voyager supports today. Other databases such as Oracle Database 23ai ship SQL/PGQ (`GRAPH_TABLE`) but are not Voyager targets yet. PostgreSQL SQL/PGQ (`sql_pgq`) stays experimental and is tested against a PostgreSQL 19 Beta 1-3 build (`postgres:19beta3`): no released PostgreSQL version has SQL/PGQ, because the feature was reverted before PostgreSQL 19 GA and removed from master, and the PostgreSQL 20 development branch has no SQL/PGQ grammar. Voyager probes server catalog support (`pg_catalog.pg_propgraph_element`) rather than checking version numbers: `voyager doctor` emits a coded warning (`POSTGRES_PGQ_UNSUPPORTED`) and `Session.execute()` raises `POSTGRES_PGQ_UNAVAILABLE` when you execute a compiled `sql_pgq` query against a PostgreSQL server without SQL/PGQ. Raw SQL strings passed to `Session.execute()` are not capability-checked, because plain text carries no dialect metadata; compile the query with `dialect="sql_pgq"` to get the coded error.

> **DuckPGQ variable-length paths:** DuckPGQ element pattern quantifiers cannot express Cypher trail results: a quantifier that allows zero hops omits the 0-hop self match, and one that allows more than one hop returns deduplicated reachable endpoints instead of one row per path, which differs from Cypher trail semantics data-dependently (a fixed-length `hops(2, 2)` can agree on one graph and differ on another). Voyager refuses every DuckPGQ quantifier other than `hops(1, 1)` with `UNSUPPORTED_FEATURE` at compile time and emits no warning, including fixed-length `hops(n, n)` with `n > 1` that previously compiled. Unbounded upper bounds (`{1,}`, `hops(1, "unbounded")`) are also refused with `UNSUPPORTED_FEATURE`. Write the hops explicitly as a chain of single-hop relationships (or use `hops(1, 1)`) when compiling for DuckPGQ.

> **Cross-engine query caveats:** `=~` (the `regex` operator) is emitted unchanged and follows the target's match mode: Neo4j and embedded Relate require the pattern to match the whole string, while FalkorDB and Apache AGE match a substring, so anchor the pattern (`^...$`) when you need whole-string matching on every engine (SQL/PGQ, DuckPGQ and ISO GQL reject the operator). On Apache AGE, `UNWIND null` (or `UNWIND $items` with `None`) returns one row whose value is `null`, whereas Neo4j, FalkorDB and Relate return no rows. FalkorDB's `toInteger` floors negative floats (`toInteger(-3.7)` returns `-4`), while Neo4j, Apache AGE, PostgreSQL SQL/PGQ, DuckPGQ and Relate truncate toward zero (`-3`). `fn.cardinality(x)` emits SQL `CARDINALITY(x)` directly for array columns on PostgreSQL SQL/PGQ; `fn.size(x)` also handles arrays through its JSONB dispatch and returns character length for strings.

> **SQL/PGQ and DuckPGQ function semantics:** `toInteger`/`toFloat` conversions use a compact guarded lowering and match Neo4j's result and error behavior for ordinary inputs. `toInteger` truncates toward zero, maps booleans to `1`/`0`, saturates out-of-range floating-point values to the signed 64-bit range and maps `NaN` to `0`. String operands allow an optional sign, decimal point and exponent (no surrounding whitespace; `'1.'` and `'.5'` are valid) and are range-checked as decimals: in-range values truncate toward zero (for example `'9.223372036854775e18'` -> `9223372036854775000` and `'-9223372036854775807.9'` -> `-9223372036854775807`), while out-of-range values such as `'1e400'`, `'9223372036854775808'`, `'9223372036854775807.9'` and `'-9223372036854775808.4'` raise a runtime database error on both dialects instead of returning `NULL` or a saturated integer; non-numeric strings, `'true'`/`'false'`, `'NaN'` and `'Infinity'` return `NULL`, and exponent fields with 11 or more digits or values `<= -2147483648` or `> 2147483648` return `NULL` (`2147483648` itself raises as out of range). `toFloat` trims ASCII spaces, tabs, newlines, carriage returns, form feeds and vertical tabs, accepts only `NaN`/`Infinity`/`+Infinity`/`-Infinity` in that spelling, preserves the sign of negative zero (`'-0'`, `'-0.0'`, `'-0.000'` and `'-0e5'` give `-0.0`), and converts numeric strings as IEEE doubles so `'1e400'` is `Infinity`, `'-1e400'` is `-Infinity`, `'1e-400'` is `0.0` and `'-1e-400'` is `-0.0` across literals and runtime values on fresh connections/plans on both dialects. `sql_pgq` dispatches on `pg_typeof`, preserving DOUBLE precision (for example `9223372036854774784.0` converts exactly to `9223372036854774784`), wrapping parameters at each reference as `(ARRAY[$p])[1]`, and guarding numeric, double and integer casts so fresh-plan constant folding cannot raise on untaken overflow/underflow branches; runtime `toInteger` text range checks use PostgreSQL `numeric`, so text strings with more than PostgreSQL numeric's 16383 fractional digits raise a runtime error (compile-time string literals still fold exactly), exponent fields outside the bounds above return `NULL`, negative-exponent underflow returns `0`, and `toFloat` handles long fractions through PostgreSQL's double-precision input parser (for example `'1.'` followed by 20000 zeros is `1.0` and `'9.'` followed by 17000 nines is `10.0`). A runtime string parameter `'true'`/`'false'` returns `NULL`, booleans and boolean expressions return `1`/`0` for `toInteger` and `NULL` for `toFloat`, and `toInteger` rejects surrounding whitespace while `toFloat` accepts the whitespace set above. `duck_pgq` dispatches on `typeof(x)`: integer types cast directly without a lossy `DOUBLE` round-trip, `FLOAT`/`DOUBLE` saturate to the 64-bit range, `BOOLEAN` maps to `1`/`0` for `toInteger` and `NULL` for `toFloat`, `DECIMAL` values convert from their text through `DECIMAL(38,19)` (up to 19 fractional digits are exact; longer scales can round) and out-of-range `DECIMAL` values saturate to the signed 64-bit range like PostgreSQL `NUMERIC` and Neo4j floating-point values, and `VARCHAR` uses regex validation plus `DECIMAL(38,19)` whose out-of-range strings raise a runtime database error (up to 19 fractional digits are exact, longer fractions or values/exponents outside the 38-digit decimal range can round, truncate or underflow; for example a `DECIMAL` cast can turn `'9.'` followed by 17000 nines into `10`, and `'0.'` followed by 1500 zeros and `1e1501` returns `0` on DuckPGQ where PostgreSQL and Neo4j return `1`). `size()` returns the element count for list/array operands and character count for strings (including runtime list parameters on PostgreSQL; the outer list dimension is counted for homogeneous nested lists such as `[[1, 2], [3, 4]]` and `[[], []]`, while ragged nested lists are rejected at bind time as malformed PostgreSQL arrays instead of matching Neo4j/DuckPGQ's outer length), rejects map and scalar literals at compile time, and returns `NULL` for other runtime values such as a map parameter or numeric column instead of raising (raw psycopg callers must encode map parameters themselves; the Voyager bridge/native/CLI lanes adapt them and return `NULL`). On PostgreSQL an untyped runtime string parameter whose value is a PostgreSQL array literal is interpreted as an array by parameter wrappers (`'{}'` gives `0` instead of Neo4j's `2`, and `'{a,b}'` gives `2` instead of `5`), and boolean `toFloat` yields `NULL` instead of raising a type error. `left`/`right`/`round` refuse literal negative lengths or precision at compile time and raise a runtime error for negative parameter values.

> **DuckPGQ property-graph DDL:** Voyager is tested against DuckDB 2.0.1 with the DuckPGQ community extension installed for that DuckDB build (`INSTALL duckpgq FROM community;`). `duckdb_extensions().extension_version` reports an opaque build hash (for example `7e300af593`), not a semantic release. DuckPGQ's `CREATE`, `ALTER` and `DROP PROPERTY GRAPH` are not transactional: `ROLLBACK` does not undo them, and dropping a property graph on a read-only database can report success while the graph returns on reopen. Voyager runs a single property-graph DDL statement (`CREATE [OR REPLACE]`, `ALTER` or `DROP PROPERTY GRAPH` with the verb as the first token, optionally followed by a trailing semicolon or comments) with no bound parameters unprepared on DuckDB, never through `con.sql`; multi-statement strings containing property-graph DDL and `EXPLAIN`/`PREPARE` forms are not guaranteed unprepared and execute as before, so send property-graph DDL as its own statement. A single property-graph DDL statement with bound parameters keeps its previous handling (DuckDB rejects bound parameters on it). In `execute_bulk`, each executed batch whose parameters mapping is empty runs a single property-graph DDL statement unprepared; normal `BulkIngestionPlan` batches carry the `batch` key and so follow the previous path. SQLAlchemy targets already execute property-graph DDL without parameters through SQLAlchemy's own execute path, so `PropertyGraph.create_all`/`drop_all` keep their previous execution for every target; `PropertyGraph` validates its graph name as a plain 1-63 character ASCII identifier for SQL/PGQ and DuckPGQ before any I/O. `GraphTableClause` validates its graph name and double-quotes its alias and column aliases. `voyager doctor --uri duckdb://...` reports the embedded engine with the coded warning `DUCKPGQ_DDL_NOT_TRANSACTIONAL`, DuckPGQ migration plans that contain property-graph DDL emit the same warning, and executing a single property-graph DDL statement with no bound parameters inside an explicit DuckDB transaction emits it as a `VoyagerTxWarning`. DuckPGQ property-graph DDL requires graph names to match `[A-Za-z_][A-Za-z0-9_]{0,62}` and refuses any other name (including a single quote, double quote or backtick) with `INVALID_INPUT` before any I/O, because DuckPGQ emits the graph name unquoted and does not persist a graph whose name contains a quote.

> **FalkorDB graph names:** over Redis/RESP one FalkorDB server holds several independent named graphs, and Voyager runs every query against one of them. Name it in the URI path (`redis://localhost:6379/social`), with `?graph=social`, or with `graph_name="social"`. Without a name, both the native client and the `falkordb` driver bridge use `voyager_graph`. Over the opt-in FalkorDB 4.x Bolt listener the server exposes a single default graph: a `bolt://` connection cannot select a named graph, so URI path, `graph_name` and `database` do not choose a graph there. Graph keys sent as RESP arguments, including FalkorDB migration lock setup, stay unrestricted; `GRAPH.CONSTRAINT` text commands emitted by the Rust DDL emitters or parsed by the Python bridge require a 1-128 character `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}` graph name, while label and property tokens keep their previous non-empty/non-whitespace handling. `validate_graph_name(graph_name, dialect=None)` validates the whole string for the default 1-63 plain rule, `"age"` (3-63 characters matching `[A-Za-z_][A-Za-z0-9_.-]{2,62}` and ending with a letter, digit, or `_`, so neither `.` nor `-`), and `"falkordb"` (1-128 text-command rule), rejecting trailing newlines; DuckDB bulk ingestion quotes every table and column identifier and rejects records with undeclared model keys when the plan declares column types.

> **Apache AGE result keys:** the SQL column-definition list in the `cypher(...) AS (...)` wrapper decides the mapping keys PostgreSQL returns, and `CompiledQuery.columns` reports those aliases. Unaliased projections therefore use the short SQL alias (for example `name`, or a disambiguated `name_1`, and a generated `col` fallback for some expressions) on Apache AGE, while the Cypher engines keep names such as `n.name` and `count(n)`. Add explicit aliases (for example `.return_(person_name=person.name, total=fn.count(person))`) when a query must use the same result keys on every engine.

> **Apache AGE known limitations:** Voyager folds only inputs it can compute at compile time before they reach AGE, and documents the remaining engine limitations. Upstream reports: [parameterised IN lists](https://github.com/apache/age/issues/2643), [string collation order](https://github.com/apache/age/issues/2644), [mixed int64/float comparison](https://github.com/apache/age/issues/2634), [`size()` on strings](https://github.com/apache/age/issues/2638), [`sum()` over a projected `avg()`](https://github.com/apache/age/issues/2635), [`DISTINCT` ordering by a projected node property](https://github.com/apache/age/issues/2636), [relationship reuse across comma-separated patterns](https://github.com/apache/age/issues/2637), [`replace()` with an empty search string](https://github.com/apache/age/issues/2639), [transactional variable-length traversal visibility](https://github.com/apache/age/issues/2653), [GIN index misses `-0.0`](https://github.com/apache/age/issues/2654), [hash index misses numerically equal `1` vs `1.0`](https://github.com/apache/age/issues/2655), [`MERGE ... ON CREATE SET` with a `CHECK` constraint](https://github.com/apache/age/issues/2658), and [`age_startnode()`/`age_endnode()` with a non-string graph name](https://github.com/apache/age/issues/2660). A literal `IN`/`NOT IN` list is emitted inline (`IN [$__v0, $__v1]`) when it is empty (`[]`) or when it contains `null` and every non-null element is a string, boolean, or integer with `|value| < 2^53` (no floats, nested lists, or maps), so AGE evaluates null three-valued logic correctly (`NOT (x IN [])` keeps rows where `x` is `NULL` and an empty list emits `[]` with no parameters); repeated identical non-empty inlined lists in one statement share their literal parameters, while every other literal list and every runtime list parameter (`IN $names`) stays a single parameter list and keeps AGE's wrong result for numeric equality or `null` members (for example `3 IN [3.0]` and `x IN [0, null]` through a parameter list). For `SET var += map`, a literal map is emitted inline as ``SET var += {`key`: $__v0, ...}`` (an empty map as `SET var += {}`) instead of a map parameter, which AGE rejects with `SET clause expects a map`; a non-literal merge value such as a parameter reference is refused at compile time with `UNSUPPORTED_FEATURE`. String ordering comparisons with two string literals fold to code-point order (`'a' < 'B'` is `false` and `'z' < 'Ā'` is `true`); all other string comparisons, including property-vs-literal and function calls, compile unchanged and follow the PostgreSQL database collation. Numeric comparisons are emitted unchanged: AGE converts mixed int64/float operands through double precision, so comparisons at or beyond 2^53 can return wrong results (`9007199254740993 = 9007199254740992.0` returns `true`, and a large-int property can compare equal to the adjacent float literal); bind both operands as the same type or normalise in application code if precision matters. In every clause (including `RETURN`, `WITH`, `WHERE`, `ORDER BY`, `DISTINCT ... ORDER BY`, aggregates, `SET`, and `CREATE` values), `char_length()`/`character_length()`/`size()` with a string-literal argument fold at compile time to the Unicode code point count (`size('😀')` and `size('甲')` return `1`, `size('e\u0301')` returns `2`, and `size('')` returns `0`; non-BMP characters count once and combining marks count separately), and a `null` literal argument folds to `null`. Non-literal arguments are emitted as AGE's standard `size(...)`, which returns UTF-8 byte lengths for strings ([upstream](https://github.com/apache/age/issues/2638)) because an untyped property may hold a list; `cardinality()` lowers to `size()` and is not folded, so `size(p.name)` and `char_length(p.name)` still report AGE byte lengths. In every clause, a `replace(source, search, replacement)` call whose three arguments are literals folds at compile time: any `null` literal folds to `null`, and all-string literals with an empty `search` fold to the Neo4j result, inserting the replacement around each UTF-16 code unit (`replace('a', '', 'x')` is `xax`, `replace('', '', 'x')` is `x`, `replace('😀', '', '|')` is `|?|?|` matching Neo4j 5.26 and 2026.04's rendered surrogate boundaries, and an empty replacement returns the source unchanged); combining marks stay separate (`replace('e\u0301', '', '|')` is `|e|́|`). Non-literal arguments and non-empty searches keep the standard `replace(...)`, which no-ops on AGE for an empty search ([upstream](https://github.com/apache/age/issues/2639)). Folded values are emitted as ordinary literal parameters, and folded constants with the same value in one statement share one parameter, so compiled text and parameter keys change where folding applies. `DISTINCT` ordering by an unprojected expression such as `RETURN DISTINCT p ORDER BY p.score` can still raise PostgreSQL's `for SELECT DISTINCT, ORDER BY expressions must appear in select list` error at runtime; project the ordering expression or order by a projected alias. Comma-separated patterns in one `MATCH` compile unchanged and AGE can reuse one relationship across them, returning more rows than other engines; connect the patterns into one path or split them into separate `MATCH` clauses. `WITH avg(...) AS mean RETURN sum(mean)` still raises AGE's missing `age_sum(double precision)` overload. Variable-length transaction visibility, GIN/hash index property scans, and `MERGE ... ON CREATE SET` against an already-satisfied `CHECK` constraint remain engine behaviours rather than query rewrites. Voyager emits Cypher `startNode()`/`endNode()` inside `cypher()` and never calls `age_startnode()`/`age_endnode()` directly, so the graph-name crash reported upstream is not reachable from Voyager-compiled queries; graph names must match Apache AGE's 3-63 character `[A-Za-z_][A-Za-z0-9_.-]{2,62}` rule (ending with a letter, digit, or `_`, so neither `.` nor `-`) before the wrapper is emitted.

> **FalkorDB numeric aggregates:** FalkorDB returns `sum()` as a float even when every input is an integer, and its wire header carries no per-column result type (`[1, name]`), so Voyager cannot tell an integer sum from a float sum and returns `7.0` where Neo4j, Memgraph and Apache AGE return `7`. `avg()` is a float on every engine. Normalise the value in application code when an integer is required.

> **Neo4j Community Edition:** uniqueness constraints are supported, but existence (`IS NOT NULL`) and key constraints require Neo4j Enterprise Edition. `create_constraints()` and `apply_schema()` apply every statement the server accepts, then raise one `VoyagerError` with code `SCHEMA_ERROR`; its `skipped` attribute lists the Enterprise-only constraint statements that were not applied. The accepted constraints (and any indexes applied by `apply_schema()`) stay in place.

---

## Contributing & Local Development

Voyager is a solo project and contributions, feedback, and constructive criticism are warmly welcome!

For local build setup instructions, testing with database containers, and contribution guidelines, please see [**CONTRIBUTING.md**](https://github.com/tanishq-kumar/voyager/blob/main/CONTRIBUTING.md).

---

## License
 
Voyager OGM is dual-licensed under either:

- **Apache License, Version 2.0** ([LICENSE-APACHE](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- **MIT License** ([LICENSE](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE) / [LICENSE-MIT](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.
