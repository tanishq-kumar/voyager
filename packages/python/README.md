# Voyager OGM for Python

**Multi-dialect Object-Graph Mapper (OGM) and query compiler for Python.**

[![PyPI](https://img.shields.io/pypi/v/voyager-ogm.svg?label=PyPI)](https://pypi.org/project/voyager-ogm/)
[![PyPI - Python Versions](https://img.shields.io/pypi/pyversions/voyager-ogm.svg)](https://pypi.org/project/voyager-ogm/)
[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)

Voyager OGM lets you define graph models with Python type annotations and build a query once as an abstract syntax tree, then compile it to the dialect your database speaks: openCypher (Neo4j, Memgraph, FalkorDB), SQL:2023 PGQ `GRAPH_TABLE` (DuckPGQ (the DuckDB extension) is the generally available SQL/PGQ target Voyager supports today; other databases such as Oracle Database 23ai ship SQL/PGQ (`GRAPH_TABLE`) but are not Voyager targets yet; PostgreSQL SQL/PGQ stays experimental and is tested against a PostgreSQL 19 Beta 1-3 build, and no released PostgreSQL version has SQL/PGQ), ISO GQL, or Apache AGE. Results stream into Polars DataFrames through the Apache Arrow C Data Interface, and optional extras add Bolt, PostgreSQL, embedded DuckDB and Relate, SQLAlchemy, NetworkX, and notebook integrations.

## Installation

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

> **Pre-1.0: minor releases may contain breaking changes.** Until 1.0.0, a new minor version (for example 0.5 → 0.6) can change the API, while patch releases (0.5.x) only fix bugs. Pin to a minor version and read the [CHANGELOG](https://github.com/tanishq-kumar/voyager/blob/main/CHANGELOG.md) before upgrading, e.g. `pip install "voyager-ogm>=0.6,<0.7"` or `voyager-ogm~=0.6.0` in `pyproject.toml` / `requirements.txt`.

A base install pulls in only `polars` and `pyarrow` (`tzdata` is added on Windows). Prebuilt wheels are available for **Python 3.11 through 3.14** on:

- **Linux**: `manylinux_2_28` on x86_64 and aarch64
- **macOS**: x86_64 and arm64
- **Windows**: x86_64

The wheels are abi3 (`cp311-abi3`), so one wheel per platform covers every supported Python version.

### Optional extras

Some integrations live behind extras so the base install stays small:

| Extra | Adds | What it enables | Install |
| :--- | :--- | :--- | :--- |
| `neo4j` | `neo4j` | Bolt bridge to Neo4j and Memgraph (`bolt://`, `neo4j://`) | `pip install "voyager-ogm[neo4j]"` |
| `age` | `psycopg[binary]` | PostgreSQL and Apache AGE bridge (`postgresql://`, `age://`) | `pip install "voyager-ogm[age]"` |
| `duckdb` | `duckdb` | Embedded DuckDB / DuckPGQ bridge (`duckdb://`; generally available SQL/PGQ target Voyager supports today) | `pip install "voyager-ogm[duckdb]"` |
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

> **DuckPGQ extension:** SQL/PGQ queries (`CREATE PROPERTY GRAPH`, `GRAPH_TABLE`) on DuckDB need DuckDB 2.0.1 or newer and the [DuckPGQ](https://duckdb.org/community_extensions/extensions/duckpgq) extension. Voyager loads it with `LOAD duckpgq;` before the first SQL/PGQ statement on a connection, including a `duckdb://` URI session and a connection that has never loaded it, and then opts that connection into DuckDB 2.0's grammar-extension API with `SET active_grammar_extensions = ['duckpgq'];`; a session that only runs plain SQL never needs it. If the extension is not installed, that first SQL/PGQ statement raises an error naming DuckPGQ and the `INSTALL duckpgq FROM community;` command; pass `install_duckpgq=True` to `Session`/`AsyncSession` to let Voyager install it first (that downloads the extension). A connection the caller already prepared with `LOAD duckpgq;` is detected, kept loaded, and gets the grammar opt-in.

> **DuckPGQ variable-length paths:** DuckPGQ element pattern quantifiers cannot express Cypher trail results: a quantifier that allows zero hops omits the 0-hop self match, and one that allows more than one hop returns deduplicated reachable endpoints instead of one row per path, which differs from Cypher trail semantics data-dependently (a fixed-length `hops(2, 2)` can agree on one graph and differ on another). Voyager refuses every DuckPGQ quantifier other than `hops(1, 1)` with `UNSUPPORTED_FEATURE` at compile time and emits no warning, including fixed-length `hops(n, n)` with `n > 1` that previously compiled. Unbounded upper bounds (`{1,}`, `hops(1, "unbounded")`) are also refused with `UNSUPPORTED_FEATURE`. Write the hops explicitly as a chain of single-hop relationships (or use `hops(1, 1)`) when compiling for DuckPGQ.

> **Cross-engine query caveats:** `=~` (the `regex` operator) is emitted unchanged and follows the target's match mode: Neo4j and embedded Relate require the pattern to match the whole string, while FalkorDB and Apache AGE match a substring, so anchor the pattern (`^...$`) when you need whole-string matching on every engine (SQL/PGQ, DuckPGQ and ISO GQL reject the operator). On Apache AGE, `UNWIND null` (or `UNWIND $items` with `None`) returns one row whose value is `null`, whereas Neo4j, FalkorDB and Relate return no rows. FalkorDB's `toInteger` floors negative floats (`toInteger(-3.7)` returns `-4`), while Neo4j, Apache AGE, PostgreSQL SQL/PGQ, DuckPGQ and Relate truncate toward zero (`-3`). `fn.cardinality(x)` emits SQL `CARDINALITY(x)` directly for array columns on PostgreSQL SQL/PGQ; `fn.size(x)` also handles arrays through its JSONB dispatch and returns character length for strings.

> **SQL/PGQ and DuckPGQ function semantics:** `toInteger`/`toFloat` conversions use a compact guarded lowering and match Neo4j's result and error behavior for ordinary inputs. `toInteger` truncates toward zero, maps booleans to `1`/`0`, saturates out-of-range floating-point values to the signed 64-bit range and maps `NaN` to `0`. String operands allow an optional sign, decimal point and exponent (no surrounding whitespace; `'1.'` and `'.5'` are valid) and are range-checked as decimals: in-range values truncate toward zero (for example `'9.223372036854775e18'` -> `9223372036854775000` and `'-9223372036854775807.9'` -> `-9223372036854775807`), while out-of-range values such as `'1e400'`, `'9223372036854775808'`, `'9223372036854775807.9'` and `'-9223372036854775808.4'` raise a runtime database error on both dialects instead of returning `NULL` or a saturated integer; non-numeric strings, `'true'`/`'false'`, `'NaN'` and `'Infinity'` return `NULL`, and exponent fields with 11 or more digits or values `<= -2147483648` or `> 2147483648` return `NULL` (`2147483648` itself raises as out of range). `toFloat` trims ASCII spaces, tabs, newlines, carriage returns, form feeds and vertical tabs, accepts only `NaN`/`Infinity`/`+Infinity`/`-Infinity` in that spelling, preserves the sign of negative zero (`'-0'`, `'-0.0'`, `'-0.000'` and `'-0e5'` give `-0.0`), and converts numeric strings as IEEE doubles so `'1e400'` is `Infinity`, `'-1e400'` is `-Infinity`, `'1e-400'` is `0.0` and `'-1e-400'` is `-0.0` across literals and runtime values on fresh connections/plans on both dialects. `sql_pgq` dispatches on `pg_typeof`, preserving DOUBLE precision (for example `9223372036854774784.0` converts exactly to `9223372036854774784`), wrapping parameters at each reference as `(ARRAY[$p])[1]`, and guarding numeric, double and integer casts so fresh-plan constant folding cannot raise on untaken overflow/underflow branches; runtime `toInteger` text range checks use PostgreSQL `numeric`, so text strings with more than PostgreSQL numeric's 16383 fractional digits raise a runtime error (compile-time string literals still fold exactly), exponent fields outside the bounds above return `NULL`, negative-exponent underflow returns `0`, and `toFloat` handles long fractions through PostgreSQL's double-precision input parser (for example `'1.'` followed by 20000 zeros is `1.0` and `'9.'` followed by 17000 nines is `10.0`). A runtime string parameter `'true'`/`'false'` returns `NULL`, booleans and boolean expressions return `1`/`0` for `toInteger` and `NULL` for `toFloat`, and `toInteger` rejects surrounding whitespace while `toFloat` accepts the whitespace set above. `duck_pgq` dispatches on `typeof(x)`: integer types cast directly without a lossy `DOUBLE` round-trip, `FLOAT`/`DOUBLE` saturate to the 64-bit range, `BOOLEAN` maps to `1`/`0` for `toInteger` and `NULL` for `toFloat`, `DECIMAL` values convert from their text through `DECIMAL(38,19)` (up to 19 fractional digits are exact; longer scales can round) and out-of-range `DECIMAL` values saturate to the signed 64-bit range like PostgreSQL `NUMERIC` and Neo4j floating-point values, and `VARCHAR` uses regex validation plus `DECIMAL(38,19)` whose out-of-range strings raise a runtime database error (up to 19 fractional digits are exact, longer fractions or values/exponents outside the 38-digit decimal range can round, truncate or underflow; for example a `DECIMAL` cast can turn `'9.'` followed by 17000 nines into `10`, and `'0.'` followed by 1500 zeros and `1e1501` returns `0` on DuckPGQ where PostgreSQL and Neo4j return `1`). `size()` returns the element count for list/array operands and character count for strings (including runtime list parameters on PostgreSQL; the outer list dimension is counted for homogeneous nested lists such as `[[1, 2], [3, 4]]` and `[[], []]`, while ragged nested lists are rejected at bind time as malformed PostgreSQL arrays instead of matching Neo4j/DuckPGQ's outer length), rejects map and scalar literals at compile time, and returns `NULL` for other runtime values such as a map parameter or numeric column instead of raising (raw psycopg callers must encode map parameters themselves; the Voyager bridge/native/CLI lanes adapt them and return `NULL`). On PostgreSQL an untyped runtime string parameter whose value is a PostgreSQL array literal is interpreted as an array by parameter wrappers (`'{}'` gives `0` instead of Neo4j's `2`, and `'{a,b}'` gives `2` instead of `5`), and boolean `toFloat` yields `NULL` instead of raising a type error. `left`/`right`/`round` refuse literal negative lengths or precision at compile time and raise a runtime error for negative parameter values.

> **DuckPGQ property-graph DDL:** Voyager is tested against DuckDB 2.0.1 with the DuckPGQ community extension installed for that DuckDB build (`INSTALL duckpgq FROM community;`). `duckdb_extensions().extension_version` reports an opaque build hash (for example `7e300af593`), not a semantic release. DuckPGQ's `CREATE`, `ALTER` and `DROP PROPERTY GRAPH` are not transactional: `ROLLBACK` does not undo them, and dropping a property graph on a read-only database can report success while the graph returns on reopen. Voyager runs a single property-graph DDL statement (`CREATE [OR REPLACE]`, `ALTER` or `DROP PROPERTY GRAPH` with the verb as the first token, optionally followed by a trailing semicolon or comments) with no bound parameters unprepared on DuckDB, never through `con.sql`; multi-statement strings containing property-graph DDL and `EXPLAIN`/`PREPARE` forms are not guaranteed unprepared and execute as before, so send property-graph DDL as its own statement. A single property-graph DDL statement with bound parameters keeps its previous handling (DuckDB rejects bound parameters on it). In `execute_bulk`, each executed batch whose parameters mapping is empty runs a single property-graph DDL statement unprepared; normal `BulkIngestionPlan` batches carry the `batch` key and so follow the previous path. SQLAlchemy targets already execute property-graph DDL without parameters through SQLAlchemy's own execute path, so `PropertyGraph.create_all`/`drop_all` keep their previous execution for every target; `PropertyGraph` validates its graph name as a plain 1-63 character ASCII identifier for SQL/PGQ and DuckPGQ before any I/O. `GraphTableClause` validates its graph name and double-quotes its alias and column aliases. `voyager doctor --uri duckdb://...` reports the embedded engine with the coded warning `DUCKPGQ_DDL_NOT_TRANSACTIONAL`, DuckPGQ migration plans that contain property-graph DDL emit the same warning, and executing a single property-graph DDL statement with no bound parameters inside an explicit DuckDB transaction emits `DUCKPGQ_DDL_NOT_TRANSACTIONAL` as a `VoyagerTxWarning`. DuckPGQ property-graph DDL requires graph names to match `[A-Za-z_][A-Za-z0-9_]{0,62}` and refuses any other name (including a single quote, double quote or backtick) with `INVALID_INPUT` before any I/O, because DuckPGQ emits the graph name unquoted and does not persist a graph whose name contains a quote.

### Pre-releases

Pre-releases (`X.Y.ZaN`) are published to [TestPyPI](https://test.pypi.org/project/voyager-ogm/), not PyPI. Install one with PyPI as the fallback index for the dependencies, with pip:

```bash
pip install --pre -i https://test.pypi.org/simple/ --extra-index-url https://pypi.org/simple/ voyager-ogm
```

or with uv:

```bash
uv pip install --prerelease allow --index https://test.pypi.org/simple/ --default-index https://pypi.org/simple/ --index-strategy unsafe-best-match voyager-ogm
```

## Quick start

Define models, build one query, and compile it to each dialect:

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

# 2. Compile to SQL:2023 PGQ (DuckDB/DuckPGQ; PostgreSQL SQL/PGQ experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)
pgq = query.compile("sql_pgq", graph_name="corp_graph")
print(pgq.statement)

# 3. Compile to ISO GQL
gql = query.compile("iso_gql")
print(gql.statement)

# 4. Target an engine profile for engine-specific compile guards
#    (for example Memgraph refuses time shapes and durations outside its grammar)
memgraph = query.compile("cypher", engine="memgraph")
print(memgraph.statement)
```

`Query.compile(..., engine=...)` and `compile_query_from_spec(..., engine=...)`
accept `postgres_pgq`, `duck_pgq`, `age`, `neo4j_community`, `neo4j_enterprise`,
`memgraph`, and `falkordb`; `engine_version=` optionally supplies the server
version for version-gated FalkorDB guards (`compile_query_from_spec` takes
`engine=` and `engine_version=` as keyword-only arguments). `Session` and
`AsyncSession` detect Memgraph and FalkorDB server products automatically on
sync/async execute, stream, columnar and transaction paths (including
guarded-literal streams inside an active transaction) and apply the matching
engine guards to their Cypher-family `Query` objects (including `cypher_25` and
the dialect aliases, parsed through the Rust dialect set); Neo4j sessions never
set an engine, and an explicit `compile(engine=...)` wins over detection.
FalkorDB is targeted when the URI scheme is `falkordb://`, `falkordbs://`,
`falkor://`, `redis://`, `rediss://`, `valkey://` or `valkeys://` (including
namespace-prefixed forms), the session dialect is `falkordb`/`falkor`, the
server product is FalkorDB, or the server product is plain Redis/Valkey (treated
as FalkorDB with an unknown version unless `module_version` is known). On
FalkorDB over Redis, `ServerInfo.module_version` is the FalkorDB graph module
version (for example `"6.0.4"` from module `ver` `60004`), read from the HELLO
module list or `MODULE LIST` for every accepted FalkorDB URI form
(`falkordb://`, `falkordbs://`, and the namespace-prefixed forms), while
`ServerInfo.version` keeps its previous Redis/Valkey server version
(`"8.10.2"`). The Python bridge reads `MODULE LIST` on each guarded statement
without caching, so a pool reconnect or failover is revalidated, and a failed
lookup is retried on the next guarded statement; the native client caches the
version per physical connection and resets it on reconnect. If the module
version is unavailable (for example an ACL error), it is `None` and the guard
fails closed; over Bolt there is no reliable FalkorDB module version, so the
4.x compatibility agent reports `module_version=None` and the guard fails
closed. `ServerInfo.to_dict()` and `repr()` include `module_version` only when
it is present.
With `engine="memgraph"` and the `cypher` dialect, a zoned `datetime.time`
raises `UNSUPPORTED_FEATURE` because Memgraph has no `time()` function; an
offset-less `localtime` is allowed only for `HH:MM:SS`, exactly 3 fractional
digits, or exactly 6 fractional digits. A `Duration` is checked against the
exact emitted text: optional day plus ordered hour/minute/second components, no
year/month/week component, no fractional day combined with a time part, and a
fraction only on the last time component; all-zero durations rewritten to
`PT0S`, fractional day alone (`P1.5D`), fractional time with an integer day
(`P1DT0.5H`), and large values still compile. With `engine="falkordb"` and a
Cypher-family dialect, a `UNION`/`UNION ALL` anywhere inside a `CALL { ... }`
subquery (including nested bodies and the Cypher 25 `CALL () { ... }` form)
raises `UNSUPPORTED_FEATURE` naming FalkorDB, the minimum fixed version `4.22.6`
and how to override (pass a known fixed `engine_version` only if you have
verified your server) when `engine_version` names an affected C-engine release
before 4.22.6 (4.x releases before 4.22.6 and earlier lines), or is missing,
unparseable or unknown (including 5.x and 7.x or later); `4.22.6 <= v < 5.0.0`
and 6.x releases (`6.0.0 <= v < 7.0.0`, the Rust engine) are allowed when
`engine_version` names them, and 5.x, 7.x or later fail closed. The guard applies
only to queries Voyager compiles (`Query` objects, `Query.compile`,
`compile_query_from_spec` with `engine=`, and CLI `--spec`): raw statement strings
and precompiled `CompiledQuery` objects passed to `Session.execute()`,
`AsyncSession.execute()`, transactions, streams or `NativeClient` are sent as
written and are not AST-inspected. Ordinary queries without a guarded
literal or shape do not probe the server product; native streams cache the
handshake `server_info` property, async paths await detection before compiling,
a failed probe is not latched and retries on the next guarded query, and if the
product is still unknown when a guarded literal or shape must be sent the call
fails closed with `UNSUPPORTED_FEATURE` asking for an explicit `engine=` instead
of sending. `dry_run=True` never performs I/O. Leaving `engine` unset keeps
emitted text and parameters unchanged.

## Query Result Entities

When a query projects whole graph entities (`RETURN a, r, p`, `collect(n)`, or `{node: a}`), `Session.execute()` returns read-only `GraphNode`, `GraphRelationship`, and `GraphPath` values on every engine and backend (Neo4j, Memgraph, FalkorDB, Apache AGE, and Relate):

```python
from voyager_ogm import GraphNode, GraphRelationship, GraphPath
from voyager_ogm.entities import json_default
import json

row = session.execute("MATCH p=(a:Person)-[r:KNOWS]->(b:Person) RETURN a, r, p").first()

node: GraphNode = row["a"]
node.id  # engine integer ID (when present)
node.element_id  # engine string element_id (Neo4j, Relate) or None
node.labels  # frozenset[str], e.g. frozenset({"Person"})
node.properties  # MappingProxyType read-only view of properties
node["name"]  # subscript, "in", len(), .get(), .keys() read properties directly

rel: GraphRelationship = row["r"]
rel.type  # "KNOWS"
rel.start_id  # start node ID
rel.end_id  # end node ID
rel["since"]  # relationship property access

path: GraphPath = row["p"]
path.nodes  # tuple[GraphNode, ...]
path.relationships  # tuple[GraphRelationship, ...]
len(path)  # number of relationships (hops)
list(path)  # iterates over path.relationships

# Equality and hashing use identity (element_id when not None, else id).
# Convert to kind-tagged dicts or JSON with .to_dict() / json_default:
payload = json.dumps(node, default=json_default)
```

In `execute_to_polars()` and `execute_to_arrow()`, entity columns contain the same `.to_dict()` shape serialized as JSON text (and native Arrow columns carry `voyager.encoding="json"` and, when homogeneous, `voyager.kind` metadata). SQL:2023 PGQ (PostgreSQL SQL/PGQ and DuckPGQ) projects scalar columns only.

## Read-only and protected sessions

`Session(uri, read_only=True)` and `AsyncSession(uri, read_only=True)` reject
mutating `Query` objects before any I/O and ask the server to reject raw writes
(Neo4j/Memgraph read access mode, with an explicit read-only `BEGIN`
transaction for Memgraph auto-commit statements and streams over any Bolt URI,
PostgreSQL/Apache AGE read-only transactions, FalkorDB `GRAPH.RO_QUERY` over
Redis). Over the opt-in FalkorDB 4.x Bolt listener, which ignores Bolt read
mode, on a read-only Bolt connection whose server product is not positively
recognised as Neo4j or Memgraph (including unrecognised or missing products),
and on a directly constructed read-only transaction fed a caller-supplied
session or transaction, the native driver and the `Neo4jBoltBridge` /
`AsyncNeo4jBoltBridge` reject statements the shared lexical mutation classifier
recognizes as mutating client-side with `ReadOnlyViolation`
(`READ_ONLY_VIOLATION`), covering execute, stream and transactions (sync and
async, including a directly constructed
`Neo4jBoltTransaction(driver, read_only=True)` or
`AsyncNeo4jBoltTransaction(..., read_only=True)`); reads such as `MATCH` and
`RETURN` still run. A native transaction opened with `read_only=True` on a
writable client (`NativeClient.begin_transaction_sync`/`begin_transaction`, or
the Rust `NativeClient::begin_transaction_with_options`) applies the same
client-side check to every statement inside it unless the server product is
positively recognised as Neo4j or Memgraph and Voyager opened the transaction
in that engine's enforced read mode. Because the classifier is lexical, unquoted identifiers spelled like
mutation keywords (for example `n.create`, `n.set`, `:Set`, `:Delete`) are also refused, while
backticked identifiers are treated as quoted names; use a `redis://` URI for server-side
`GRAPH.RO_QUERY` if you need those identifiers. A DuckDB file is opened in
DuckDB's own read-only mode. When Voyager cannot enforce read-only for a backend
or a caller-supplied handle, construction raises `READ_ONLY_UNSUPPORTED` instead
of silently running writes; pass a URI or a handle that is already read-only.

`read_only` is a guardrail, not a security boundary. Database-role permissions
are the authorization boundary. Read-only bridges and sessions classify statements
before sending them to PostgreSQL/AGE (catching `DO`, `COPY`, and lexical
errors with `standard_conforming_strings`), DuckDB (enforcing the DuckDB read
allowlist, blocking `INSTALL` inside `ensure_duckpgq`, and setting
`autoinstall_known_extensions = false`), FalkorDB, Relate, and ambiguous Bolt
targets, and a caller-supplied driver/bridge is never mutated.

`protected=True` blocks destructive `Query`, `CompiledQuery`, raw statement strings,
known destructive procedures, SchemaManager drop helpers and destructive or unclassifiable
bulk-plan statements unless `allow_destructive=True` is also set. `Query` and
`CompiledQuery` run parameter-aware classification over merged runtime parameters
(refusing runtime parameter keys with the reserved `__v` prefix in every mode);
protected sessions, profiles, `CompiledQuery` inputs without destructive metadata,
and `enforce_statement_policy(..., protected=True)` lex raw statements with the target engine's
rules (SQL for PostgreSQL, Apache AGE and DuckDB; Cypher for Neo4j, Memgraph, FalkorDB, Relate and
ISO GQL), refuse destructive clauses, known destructive procedures, schema and admin statements,
lexical errors, unknown statement kinds and any procedure call in a Cypher statement that is not on
its Cypher target's read-only allowlist (including calls after `YIELD`, after another `CALL`, or
inside subqueries; PostgreSQL, PostgreSQL SQL/PGQ, Apache AGE outer SQL and `cypher()` bodies and
DuckDB have no known read procedures, so SQL `CALL` is refused there and on target `unknown`;
DuckDB keeps its own SQL read-statement allowlist, including plain `FROM`-first, `PIVOT`, and
`UNPIVOT` forms), classify SQL `SELECT ... INTO` as a
schema-creating write when a statement whose main verb is `SELECT` (including after `WITH`/CTEs
and inside `EXPLAIN`) has any top-level `INTO` keyword not directly preceded by `AS` or `.` and not
part of `INSERT INTO`, `MERGE INTO` or `COPY ... INTO` (so `SELECT 1 AS into`, `SELECT t.into
FROM t` and string literals stay reads), and treat backticked names as quoted identifiers rather
than keywords.
`dry_run=True` still runs these governance checks without network I/O and
reports `validated=False` for raw strings that were not parsed. The engine
guard applies on a dry run only when an engine was explicitly selected or
already detected on the session; a fresh dry run never probes the server. `add_hook(...)`
can veto every execution path, including streams, columnar exports, and bulk
batches, through `before_execute`.

`MigrationRunner` inherits `read_only` and `protected` from its `source` handle
or profile and refuses overrides that would relax them (`read_only=False` or
`protected=False` without `allow_destructive=True`) at construction and per-call
(`plan`, `upgrade`, `downgrade`). Connected PostgreSQL and Apache AGE migration
runs re-check raw steps against the server's `standard_conforming_strings`
setting after connect, declarative steps verify emitted DDL against the step
kind's allowed statement shapes, and individual destructive steps may be approved
with `allow_destructive_steps=["<rev>:<idx>:<digest12>"]` using the digest
printed by `migrate plan` (CLI `--allow-destructive-steps`).

## Identity map guarantees and non-guarantees

`Session` and `AsyncSession` enable the identity map by default (`enable_identity_map=True`); pass `enable_identity_map=False` or set `VOYAGER_IDENTITY_MAP=false` to disable it. The map is scoped to one session object, not to a transaction: it starts empty, is kept for the life of the session (unless cleared or evicted), is cleared by `session.clear()` and `session.close()`, and is restored to its pre-transaction/pre-unit-of-work snapshot on rollback.

**Guarantees**
- **Same object for mapped nodes and relationships**: with the map enabled, loading the same node or relationship through `session.query(Model)` (`.all()`, `.first()`, iteration), relationship navigation (`.all()`, `.first()`, `.one()`, `.filter()`, `.with_edges()`), `session.hydrate(...)`, `session.register(...)`, or `selectinload` within one session returns the exact same in-memory Python object with pending edits intact; `AsyncSession` has the same guarantees. `session.get(Model, pk)` is a zero-I/O lookup in the same map and returns that object (or `None` when absent or disabled); it never queries the database.
- **Identity keys per engine**: node identity is the engine element identity on Neo4j, Memgraph, Apache AGE, and Relate. On FalkorDB, nodes with a declared primary key or an `id` field key by `(storage_label, primary_key)` (an `id`-only model keys on `(storage_label, id)`); only nodes with neither a declared primary key nor an `id` field fall back to raw `id(n)`. SQL/PGQ, DuckPGQ, and ISO GQL project no element identity and key nodes by `(storage_label, primary_key)` (or `id` fallback) where available. Relationships use native element identity where available and a declared primary key otherwise (FalkorDB prefers a declared primary key when present). A `(storage_label, primary_key)` index supports `session.get(...)` and matches PK-known objects to element-keyed instances. Rows with no usable key (no element identity and no primary key or `id`) hydrate without registration.
- **Memory retention**: clean mapped objects are held weakly (`WeakValueDictionary`). A mapped node with unflushed edits is also held strongly until `flush()` or `save()` clears its dirty state (or `clear()`, `evict()`, or rollback discards it); a mapped relationship with unflushed edits is held strongly until `clear()`, `evict()`, or rollback. Long read loops therefore do not grow the map without bound.
- **Scope cleanup and rollback**: `session.clear()` drops every mapped object, index entry, pending flush registration, loaded relationship cache and staged unflushed relationship write; `session.evict(entity)` removes one object and any loaded relationship caches that reference it; `session.close()` clears the map. A `session.transaction()` or `session.unit_of_work()` snapshots tracked state at begin and at each savepoint: rollback restores values, dirty fields, element metadata and map membership for pre-existing objects, removes objects loaded or registered inside the scope, and restores/clears loaded relationship caches; commit keeps them. `UnitOfWork` emits `UNIT_OF_WORK_IDENTITY_MAP_DISABLED` when the map is off.
- **Eager loading and loaded relationship caches**: `selectinload(...)` hydrates targets and edges through the identity map when enabled and populates per-instance relationship caches so later `.all()`, `.first()`, `.one()`, and `.with_edges()` calls perform no extra I/O, including an empty `[]` for parents with zero neighbors. Lazy relationship navigation and `with_edges()` hydrate through the identity map but do not populate a cache by themselves; only `selectinload` (or refreshing an existing cache entry with `refresh=True`) does. Loaded caches invalidate on `flush()` of staged `connect()`/`disconnect()`, `session.clear()`, `session.evict()`, and transaction/unit-of-work rollback, but not after bulk ingestion, `Query` writes, or raw `session.execute(...)`; use `refresh=True` or `session.clear()` after those. With `enable_identity_map=False`, `selectinload` still populates per-instance caches and stops at the configured path depth, but shared targets and cycle back-edges are separate instances; its hydrated targets and edges are attached to the session but not registered for flush.

**Non-guarantees**
- The identity map is not shared across sessions, processes, or threads; each session owns its map. With `enable_identity_map=False` (or `VOYAGER_IDENTITY_MAP=false`), `session.get(...)` returns `None`, loads are not deduplicated, and `session.query(Model)`, relationship navigation (`.all()`, `.first()`, `.one()`, `.filter()`, `.with_edges()`, sync or async), and `selectinload` return fresh instances attached to the session but not registered for flush; explicit `session.register(entity)` calls and `entity.save()` still write on `flush()`.
- Raw `session.execute(...)`, `session.query(Model).execute()`, streams (`session.stream(...)`, `transaction.stream(...)`) and columnar exports (`execute_to_polars()`, `execute_to_arrow()`) do not hydrate or register entities. `session.execute(...)` returns raw immutable `GraphNode`/`GraphRelationship` values that you bind with `session.hydrate(...)`. Bulk paths (`run_bulk`, `bulk_create`, `bulk_upsert`, `bulk_create_relationships`, CSV/Parquet ingestion, and property `flush()`/`save()` writes), plus `Query.create` / `Query.merge` / `Query.delete`, do not populate the identity map, refresh already-mapped objects, or invalidate loaded relationship caches; the one exception is a `flush()` that writes staged `connect()`/`disconnect()` operations, which does invalidate them as stated above.
- Returning a mapped object does not refresh its values from the loaded row: pending in-memory edits are kept. A hydrated relationship with neither element identity nor a declared primary key is not mapped and cannot be mutated (`NO_ELEMENT_IDENTITY`); a PK-less relationship model on SQL/PGQ/DuckPGQ is likewise not mapped.
- On FalkorDB, nodes with neither a declared primary key nor an `id` field key on raw integer `id(n)`, which the engine can reuse after deletion; call `session.evict(node)` after deleting such a node before loading another node with the same storage label. Reuse by a different label/model evicts the stale entry automatically. Flushing does not write standalone relationship property edits (use relationship navigation `connect()`/`disconnect()` or `Query`).

## Features

- **Multi-dialect query compilation** for openCypher, SQL:2023 PGQ (`GRAPH_TABLE`), ISO GQL, and Apache AGE ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#1-multi-dialect-query-compilation), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/08_multi_dialect_compilation.py)).
- **Zero-copy Apache Arrow and Polars streaming** through the Arrow C Data Interface, without materializing Python objects ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#2-zero-copy-apache-arrow--polars-streaming), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/21_data_science_polars_streaming.py)).
- **Rule-based query optimizer** with node, edge and `EXISTS`/`COUNT` subquery predicate pushdown (node and edge pushdown stay within the `MATCH` that owns the `WHERE` and only for variables no earlier clause binds, never moving across an `OPTIONAL MATCH` or into an earlier clause; including a typed comparison, literal-list `IN` and node-label atom grammar through pure pass-through `WITH` clauses, with relationship property comparisons allowed), constant folding, and dead-clause elimination ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#3-rule-based-query-optimizer), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/10_query_optimizer_constant_folding.py)).
- **Complex expressions and graph functions** for arithmetic trees, string operations, and built-in graph functions ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#4-complex-expressions--graph-functions), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/12_vector_and_fulltext_search.py)).
- **Real transactions, identity map, and unit of work** for batched writes and consistent in-memory objects, with exact guarantees in [Identity map guarantees and non-guarantees](#identity-map-guarantees-and-non-guarantees) ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#5-real-database-transactions-in-memory-identity-map--unit-of-work), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/18_transactions_and_identity_map.py)). FalkorDB raises transaction errors because Redis `MULTI`/`EXEC` cannot roll back, and FalkorDB over its 4.x Bolt listener refuses explicit transactions with `UNSUPPORTED_FEATURE` because Bolt `ROLLBACK` is not honoured; use auto-commit statements or the `redis://` URI semantics, which also have no rollback. On FalkorDB over Bolt the Bolt bridge never opens a Bolt transaction (even when configured with `memgraph://`, `engine="memgraph"` or `read_only=True`) and keeps `database`, `timeout`, `tx_metadata`, `bookmarks` and read mode off the vendor query/session so auto-commit state stays consistent. With `engine="memgraph"` or a `memgraph://` URI, Memgraph option validation still runs first, so per-call `bookmarks` and any `database` other than `memgraph` are rejected with `UNSUPPORTED_OPTION`; the accepted `timeout`, `tx_metadata` and read mode are then dropped. The async bridge enforces per-call `timeout` client-side (cancelling and discarding the vendor session and raising `TIMEOUT`), while the synchronous bridge emits `DRIVER_OPTION_IGNORED` for `timeout` and does not enforce it. Closing the Bolt bridge or session on a detected FalkorDB-over-Bolt server kills the vendor driver's pooled connections before the driver closes, so the 4.x listener receives no `GOODBYE` frame, matching the Rust driver.
- **Interactive graph viewer** with force-directed physics, schema legend chips, and an inspector drawer ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#6-interactive-graph-viewer), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/27_marimo_graphrag_demo.py)).
- **Database compatibility** with Neo4j, Memgraph, Apache AGE, DuckDB/DuckPGQ, FalkorDB, PostgreSQL, and embedded Relate ([overview](https://github.com/tanishq-kumar/voyager/blob/main/README.md#database-compatibility), [example](https://github.com/tanishq-kumar/voyager/blob/main/examples/python/31_live_multi_engine_execution.py)).

## Links

- **Repository**: <https://github.com/tanishq-kumar/voyager>
- **Changelog**: <https://github.com/tanishq-kumar/voyager/blob/main/CHANGELOG.md>
- **Contributing**: <https://github.com/tanishq-kumar/voyager/blob/main/CONTRIBUTING.md>
- **Issue tracker**: <https://github.com/tanishq-kumar/voyager/issues>
- **Rust crates**: [`voyager-ogm`](https://crates.io/crates/voyager-ogm), [`voyager-drivers`](https://crates.io/crates/voyager-drivers), and [`voyager-cli`](https://crates.io/crates/voyager-cli) on crates.io.
- **License**: [MIT](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT) OR [Apache-2.0](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE), at your option.

## License

Voyager OGM is dual-licensed under either the [MIT License](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT) or the [Apache License, Version 2.0](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE), at your option.
