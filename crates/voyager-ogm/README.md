# voyager-ogm

[![crates.io](https://img.shields.io/crates/v/voyager-ogm.svg)](https://crates.io/crates/voyager-ogm)
[![docs.rs](https://img.shields.io/docsrs/voyager-ogm.svg)](https://docs.rs/voyager-ogm)
[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)
[![MSRV](https://img.shields.io/badge/MSRV-1.98-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/Cargo.toml)

`voyager-ogm` is the core of Voyager OGM: a vendor-neutral Object-Graph Mapper and AST query compiler in safe Rust (`#![forbid(unsafe_code)]`). Build a query once with the fluent `QueryBuilder`, optimize it, and compile it to openCypher 9/25, SQL:2023 PGQ (`GRAPH_TABLE`, DuckDB/DuckPGQ), ISO GQL, or Apache AGE.

> Status: pre-1.0. Breaking changes may land in minor releases.

## Install

```bash
cargo add voyager-ogm
```

| Feature | Default | Enables |
| :--- | :--- | :--- |
| `serde` | yes | Serialization derives on AST, schema, topology, governance, optimizer, compiler and error types, and the `schema_ir`, `spec` (including `spec::export`) and `SchemaDiff`/`SchemaChange` APIs; required by `config` and `migrations` |
| `migrations` | no | Versioned schema migrations engine, `voyager.sum` checksums (`sha2`), and drift/lint helpers |
| `config` | no | Project configuration discovery and serialization (`voyager.toml`, `.voyager.local.toml`, `pyproject.toml`), `.env` parsing, and `schema_command` trust |
| `arrow` | no | Apache Arrow bridge (`arrow-array`, `arrow-schema`) for columnar results |

For a minimal core build without `serde`, use `cargo add voyager-ogm --no-default-features`; opt in to extras with `--features migrations,config,arrow`.

## Examples

Each snippet below is a doctest and runs as printed.

### Build and emit Cypher

```rust
# use voyager_ogm::builder::QueryBuilder;
# use voyager_ogm::emitters::CypherEmitter;
# use voyager_ogm::visitor::AstVisitor;
let mut builder = QueryBuilder::new();
builder
    .r#match()
    .node(Some("p"), vec!["Person"])
    .to(vec!["ACTED_IN"], Some("r"))
    .node(Some("m"), vec!["Movie"])
    .where_gt("p", "age", 21)
    .r#return()
    .field("p", "name", Some("actor"))
    .field("m", "title", Some("movie"));

let (arena, root) = builder.build();
let mut emitter = CypherEmitter::new();
let compiled = emitter.visit_query(&arena, root).unwrap();
assert!(compiled.statement.starts_with("MATCH"));
```

### Emit the same AST for other dialects

```rust
# use voyager_ogm::builder::QueryBuilder;
# use voyager_ogm::emitters::{IsoGqlEmitter, SqlPgqEmitter};
# use voyager_ogm::visitor::AstVisitor;
let mut builder = QueryBuilder::new();
builder
    .r#match()
    .node(Some("p"), vec!["Person"])
    .to(vec!["ACTED_IN"], Some("r"))
    .node(Some("m"), vec!["Movie"])
    .r#return()
    .field("p", "name", Some("actor"))
    .field("m", "title", Some("movie"));

let (arena, root) = builder.build();

let mut pgq = SqlPgqEmitter::new("cinema_graph");
let sql = pgq.visit_query(&arena, root).unwrap();
assert!(sql.statement.contains("GRAPH_TABLE"));

let mut gql = IsoGqlEmitter::new();
let iso = gql.visit_query(&arena, root).unwrap();
assert!(iso.statement.starts_with("MATCH"));
```

### Semantic shortcuts

```rust
# use voyager_ogm::builder::QueryBuilder;
# use voyager_ogm::emitters::CypherEmitter;
# use voyager_ogm::visitor::AstVisitor;
let mut builder = QueryBuilder::new();
builder
    .node(Some("p"), vec!["Person"]) // bound as `p`
    .out_edge(vec!["KNOWS"], Some("r"))
    .node(Some("friend"), vec!["Person"])
    .where_contains("p", "name", "Keanu")
    .where_gte("friend", "age", 18)
    .field("friend", "name", Some("friend_name"))
    .field("friend", "city", Some("city"))
    .order_by_desc("friend", "age")
    .limit(25);

let (arena, root) = builder.build();
let mut emitter = CypherEmitter::new();
let compiled = emitter.visit_query(&arena, root).unwrap();
assert!(compiled.statement.contains("CONTAINS"));
```

### Set operations

Combine two complete queries with `union_all()` (keeps duplicates) or `union()` (deduplicates). Both branches must return the same number of columns with the same output names in the same order; give every branch projection the same alias. Mixing `union` and `union_all` on one chain is rejected.

```rust
# use voyager_ogm::builder::QueryBuilder;
# use voyager_ogm::compile::{compile, CompileOptions, Dialect};
let mut people = QueryBuilder::new();
people
    .match_node(Some("p"), vec!["Person"])
    .field("p", "name", Some("name"));
let mut employees = QueryBuilder::new();
employees
    .match_node(Some("p"), vec!["Employee"])
    .field("p", "name", Some("name"));
people.union_all(employees);
let output = people.ident("name");
people.order_by(output, true).limit(10);

let compiled = compile(people, Dialect::Cypher25, &CompileOptions::default()).unwrap();
assert!(compiled.statement.contains("UNION ALL"));
assert!(
    compiled
        .statement
        .contains("NEXT RETURN name ORDER BY name ASC LIMIT 10")
);
```

`order_by()` / `skip()` / `limit()` called after `union()` / `union_all()` apply to the combined result; any other clause (including another projection) is rejected with `INVALID_CLAUSE` because the union is the final statement. Whole-union pagination is lowered per dialect:

- Cypher 25 and ISO GQL append `NEXT RETURN` and require an explicit alias on every branch projection that is not a bare variable.
- Apache AGE applies `ORDER BY` / `LIMIT` / `OFFSET` on the outer PostgreSQL `SELECT`, so a whole-union `SKIP`/`LIMIT` must be a literal row count; parameterised pagination is rejected with `UNSUPPORTED_FEATURE`.
- SQL/PGQ and DuckPGQ apply the outer SQL `ORDER BY` / `LIMIT` / `OFFSET`.
- openCypher and FalkorDB reject whole-union pagination with `UNSUPPORTED_FEATURE`; order and page each branch instead.

### Direct AST allocation

`QueryAstArena` is the same contiguous arena the builder writes to. Allocate nodes directly when you need full control:

```rust
# use voyager_ogm::ast::*;
# use voyager_ogm::emitters::IsoGqlEmitter;
# use voyager_ogm::visitor::AstVisitor;
let mut arena = QueryAstArena::new();

let node = arena.alloc(AstNode::NodePattern {
    variable: Some("p".into()),
    label_expression: LabelExpression::from_labels(["Person", "Developer"]),
    predicates: vec![],
});
let matched = arena.alloc(AstNode::MatchClause {
    optional: false,
    paths: vec![node],
    where_clause: None,
});
let target = arena.alloc(AstNode::Identifier("p".into()));
let property = arena.alloc(AstNode::PropertyAccess {
    target,
    property: "name".into(),
});
let returned = arena.alloc(AstNode::ReturnClause {
    distinct: false,
    projections: vec![ProjectionItem {
        expression: property,
        alias: Some("dev_name".into()),
        aggregation: None,
        is_wildcard: false,
    }],
    order_by: vec![],
    skip: None,
    limit: Some(PaginationValue::Count(10)),
});
let root = arena.alloc(AstNode::QueryStatement {
    execution_mode: ExecutionMode::Normal,
    clauses: vec![
        QueryClause::Match(matched),
        QueryClause::Return(returned),
    ],
});

let mut emitter = IsoGqlEmitter::new();
let compiled = emitter.visit_query(&arena, root).unwrap();
assert!(compiled.statement.contains("dev_name"));
```

More runnable examples live in [`crates/voyager-ogm/examples`](https://github.com/tanishq-kumar/voyager/tree/main/crates/voyager-ogm/examples); run one with `cargo run -p voyager-ogm --example 01_step_by_step_chaining`.

## Supported dialects

Compile through `compile` or `QueryBuilder::compile` with a `Dialect`: it selects the emitter flavour for Cypher 25, FalkorDB and DuckPGQ, runs the optimizer and engine guards, and returns a `CompiledQuery`. The low-level emitters below implement `AstVisitor` directly, skip the optimizer and engine guards, and do not switch flavours by themselves; use them only for raw AST emission.

| Dialect | `Dialect` | Low-level emitter | Targets |
| :--- | :--- | :--- | :--- |
| openCypher 9 / Cypher 25 | `Dialect::Cypher`, `Dialect::Cypher25` | `CypherEmitter` | Neo4j, Memgraph, FalkorDB |
| SQL:2023 PGQ (`GRAPH_TABLE`) | `Dialect::SqlPgq`, `Dialect::DuckPgq` | `SqlPgqEmitter` | DuckDB/DuckPGQ, PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) |
| ISO GQL (ISO/IEC 39075:2024) | `Dialect::IsoGql` | `IsoGqlEmitter` | Standard GQL engines |
| Apache AGE | `Dialect::Age { graph_name }` | `AgeEmitter` | Cypher-in-SQL on PostgreSQL |

`CompileOptions` carries an optional `engine: Option<EngineTarget>` (set it with
`CompileOptions::with_engine`) and an optional `engine_version: Option<String>`
(set it with `CompileOptions::with_engine_version`) for version-gated guards.
`SpecCompileOptions` (used by `voyager_ogm::spec::compile` and
`compile_with_report`) carries the same `engine` and `engine_version` fields, so
Query Spec documents are guarded through the public Rust API too; its cache key
includes both values. The guards run on the AST that Voyager compiles; raw
statement text is never inspected. `None` for the engine keeps dialect emission
byte-identical;
`EngineTarget::Memgraph` with `Dialect::Cypher` refuses, with
`UNSUPPORTED_FEATURE` on the optimized AST, a zoned time literal (Memgraph has
no `time()` function), an offset-less `localtime()` literal outside
`HH:MM:SS`/exactly 3 fractional digits/exactly 6 fractional digits, and a
duration outside the exact emitted grammar: optional day plus ordered
hour/minute/second components, no year/month/week component, no fractional day
combined with a time part, and a fraction only on the last time component.
All-zero durations the emitter rewrites to `PT0S` and accepted day/time shapes
such as `P1.5D`, `P1DT0.5H` and large values stay allowed.
`EngineTarget::FalkorDb` with `Dialect::Cypher`, `Dialect::Cypher25` or
`Dialect::FalkorDb` refuses a `UNION` or `UNION ALL` anywhere inside a
`CALL { ... }` subquery (including nested `CALL` bodies and the Cypher 25
`CALL () { ... }` form) with `UNSUPPORTED_FEATURE` naming FalkorDB, the minimum
fixed version `4.22.6` and the `engine_version` override hint when
`engine_version` is absent, unparseable or unknown (including 5.x and 7.x or
later), or names an affected C-engine release before 4.22.6 (4.x releases before
4.22.6 and earlier lines). Versions `4.22.6 <= v < 5.0.0` and 6.x releases
(`6.0.0 <= v < 7.0.0`, the Rust engine) allow the shape unchanged; 5.x and 7.x
or later fail closed. Both walkers are iterative with no depth cutoff, so deeply
nested expressions and subqueries are still checked. Other engines and dialects
are unchanged.

DDL helpers for schema, constraints, indexes, vector, and full-text indexes are exported from the crate root.

## Related projects

`voyager-ogm` compiles queries; [`voyager-drivers`](https://crates.io/crates/voyager-drivers) executes them over Bolt, PostgreSQL, and Redis; [`voyager-cli`](https://crates.io/crates/voyager-cli) installs the `voyager` binary. Python users get the same compiler in the [`voyager-ogm`](https://pypi.org/project/voyager-ogm/) package on PyPI.

## MSRV

Rust **1.98.0** (the workspace `rust-version`).

## License

MIT OR Apache-2.0. See [LICENSE-MIT](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT) and [LICENSE-APACHE](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE).

## Links

- Repository: <https://github.com/tanishq-kumar/voyager>
- API docs: <https://docs.rs/voyager-ogm>
- Changelog: <https://github.com/tanishq-kumar/voyager/blob/main/CHANGELOG.md>
