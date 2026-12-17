# voyager-lex

[![crates.io](https://img.shields.io/crates/v/voyager-lex.svg)](https://crates.io/crates/voyager-lex)
[![docs.rs](https://img.shields.io/docsrs/voyager-lex.svg)](https://docs.rs/voyager-lex)
[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)
[![MSRV](https://img.shields.io/badge/MSRV-1.87-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/Cargo.toml)

Zero-copy, `#![no_std]`, dependency-free SQL and Cypher lexer for Voyager OGM (`#![forbid(unsafe_code)]`).

`voyager-lex` tokenizes queries across PostgreSQL (with `standard_conforming_strings` on or off, plus PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)), DuckDB/DuckPGQ, openCypher (Neo4j 5, Cypher 25, Memgraph, FalkorDB), Apache AGE `cypher()` bodies, and ISO GQL using one streaming byte scanner parameterized by [`DialectConfig`].

## Install

```bash
cargo add voyager-lex
```

| Feature | Default | Enables |
| :--- | :--- | :--- |
| `std` | yes | Implies `alloc`; there is no `std`-only API |
| `alloc` | via `std` | [`tokenize_vec`] convenience helper returning `alloc::vec::Vec<Token>` |

For a minimal `no_std` build with zero allocations:

```bash
cargo add voyager-lex --no-default-features
```

## Quick Start

```rust
use voyager_lex::{DialectConfig, Lexer, TokenKind, byte_offset_to_line_col, split_statements};

let sql = "SELECT $é$hello;world$é$, $1 FROM tbl -- note\n;\nDROP TABLE x;";
let mut tokens = Lexer::new(sql, DialectConfig::SQL_POSTGRES).non_trivia();

assert_eq!(tokens.next().map(|t| (t.kind, t.text(sql))), Some((TokenKind::Ident, "SELECT")));
assert!(matches!(
    tokens.next().map(|t| t.kind),
    Some(TokenKind::DollarStringLit { tag_len: 4 })
));

let stmts: usize = split_statements(sql, DialectConfig::SQL_POSTGRES)
    .filter(|s| s.has_code)
    .count();
assert_eq!(stmts, 2);

let second_stmt = split_statements(sql, DialectConfig::SQL_POSTGRES)
    .nth(1)
    .unwrap();
assert_eq!(byte_offset_to_line_col(sql, second_stmt.span.start as usize), (2, 2));
```

## Dialect Presets

- `DialectConfig::SQL_POSTGRES` / `DialectConfig::SQL_POSTGRES_SCS_OFF` / `DialectConfig::sql_postgres(scs)`
- `DialectConfig::SQL_POSTGRES_PGQ` (PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build))
- `DialectConfig::sql_postgres_age(scs)` (outer Apache AGE SQL with `%s` placeholder support)
- `DialectConfig::SQL_DUCKDB` / `DialectConfig::SQL_DUCKPGQ`
- `DialectConfig::CYPHER_NEO4J` / `DialectConfig::CYPHER_NEO4J_5` / `DialectConfig::CYPHER_25`
- `DialectConfig::CYPHER_MEMGRAPH`
- `DialectConfig::CYPHER_FALKORDB`
- `DialectConfig::CYPHER_AGE_BODY`
- `DialectConfig::ISO_GQL`

## Conformance Coverage

The JSON conformance table is checked offline for every preset. Live lanes exist for PostgreSQL 19, PostgreSQL 18 with Apache AGE (including `cypher()` bodies), Neo4j 5, Neo4j 2026.04, FalkorDB, and Memgraph. The Memgraph lane is opt-in (`VOYAGER_LEX_MEMGRAPH=1`) because that engine has crashed under adversarial probes, and it asserts only the cases marked verified while leaving the rest explicitly `unverified`. DuckDB is checked against the embedded `duckdb` Python package on an in-memory database, not against a live server. The DuckDB whitespace set is swept over every `Cf`, `Zs`, `Zl`, `Zp`, and `Cc` code point by `tests/duckdb_whitespace_sweep.py`, which compares the engine with the lexer's set. ISO GQL has no live engine lane and is spec-only, unverified against a server.

## Statement Splitting Contract

[`split_statements`] yields one segment per top-level `;`, including empty and trivia-only segments (`has_code == false`). A leading `;` therefore produces an empty first segment, `;;` produces two, and a trailing `;` does not produce an extra final segment. Segment spans include leading trivia and exclude the terminating `;`. Callers that ask "is this exactly one statement?" must filter on `has_code` (and often `!has_error`), not on `count() > 1`.

## Fail-Closed Error Tokens

Unterminated strings, quoted identifiers, dollar-quoted strings, and block comments emit `TokenKind::Error(LexErrorKind::...)` spanning through EOF rather than panicking or silently treating the input as valid. [`TokenKind::Symbol`] is also fail-closed for guardrails: a server may reject or reinterpret a symbol byte, so guardrail callers must not treat it as ordinary code. The PostgreSQL/Apache AGE driver guards apply the `Error` rule (they refuse unterminated input and report the construct and byte offset as `UNTERMINATED_QUERY_TEXT`) and classify the leading keyword otherwise; they do not reject a statement merely because a `Symbol` token occurs inside it.

## Performance

The Criterion bench (`benches/lexer_bench.rs`) is kept as a tracked follow-up. On this laptop the 90-byte SQL fixture measured roughly 109-126 MiB/s (634-739 ns) and the larger fixtures reached roughly 135-263 MiB/s; the design's aspirational 500 MB/s and under-200-ns budget is not met yet.

The first caller on the hot path is `voyager_drivers::postgres::prepare_postgres_statement`. `bench_security_overhead` section 3 measures that preparation on the same 81-byte statement with warmup and the median of five runs: `origin/main` `ae4cc57` measured 1.21 µs/op and the lexer-backed implementation measured 1.46 µs/op, about +0.25 µs per call (+21%). The absolute cost is about 0.25% of a local database round trip (>=100 µs). The COPY and read-only guards share one lexical pass per call instead of scanning once per guard; the separate multi-statement check is its own pass.
