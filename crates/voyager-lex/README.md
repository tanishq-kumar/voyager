# voyager-lex

[![crates.io](https://img.shields.io/crates/v/voyager-lex.svg)](https://crates.io/crates/voyager-lex)
[![docs.rs](https://img.shields.io/docsrs/voyager-lex.svg)](https://docs.rs/voyager-lex)
[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)
[![MSRV](https://img.shields.io/badge/MSRV-1.98-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/Cargo.toml)

**A fast, safe lexer for SQL and Cypher that reads a query the way each database does.**

`voyager-lex` splits query text into tokens: identifiers, strings, parameters, comments and punctuation. It supports PostgreSQL, DuckDB, Neo4j, Memgraph, FalkorDB, Apache AGE and ISO GQL. You choose the dialect, and the lexer applies that engine's rules for strings, comments, quoting and parameters.

- **Zero-copy.** Every token is a byte span into your original string. `token.text(src)` returns a `&str` slice into it, so the lexer copies nothing and allocates nothing.
- **`#![no_std]`, no dependencies.** It needs only `core`, so it builds for embedded targets and WebAssembly. The optional `alloc` feature adds helpers that return a `Vec` or a `String`.
- **`#![forbid(unsafe_code)]`.** The crate contains no `unsafe` code.
- **Fail-closed.** Malformed input, such as an unterminated string or comment, becomes an explicit error token with a byte offset. The lexer never panics on it and never treats it as valid.
- **Tested against real engines.** One conformance table is checked offline for every dialect and replayed against live PostgreSQL, Apache AGE, Neo4j, FalkorDB and Memgraph servers.

Voyager uses this crate to inspect statements before they reach a database:
- the read-only and multi-statement guards in [`voyager-drivers`](https://crates.io/crates/voyager-drivers);
- the migration loader in [`voyager-ogm`](https://crates.io/crates/voyager-ogm);
- statement splitting in the `voyager` shell.

Other tools that need to understand query text without parsing it fully can use it the same way: linters, editors, query loggers and proxies.

## Why a dialect-aware lexer?

The same characters mean different things to different databases:

| Input | PostgreSQL | Cypher (Neo4j) |
| :--- | :--- | :--- |
| `"name"` | quoted identifier | string literal |
| `$1` | positional parameter | named parameter called `1` |
| `` `col` `` | `` ` `` is an unknown symbol | quoted identifier |
| `'it\'s'` | with `standard_conforming_strings` on: the string `'it\'`, then `s`, then an unterminated string | one string; `\'` is an escape |
| `$$ ; $$` | one dollar-quoted string; the `;` is text | `$` symbols around a real `;` |
| `// note` | two division operators | a line comment |

A guard that asks "is this one read-only statement?" must split the text exactly as the server will. Otherwise a `;` hidden in a string, or a statement hidden in a comment, slips past it. `voyager-lex` makes each of these rules an explicit setting of the dialect.

## What it is not

It is a lexer, not a parser. It produces a flat stream of tokens and does not build a syntax tree or check grammar.

Keywords come out as `TokenKind::Ident`. You can match them case-insensitively, and the token set does not change when a database adds a keyword.

## Install

```bash
cargo add voyager-lex
```

| Feature | Default | Enables |
| :--- | :--- | :--- |
| `std` | yes | Implies `alloc`; there is no `std`-only API |
| `alloc` | via `std` | [`tokenize_vec`](https://docs.rs/voyager-lex/latest/voyager_lex/fn.tokenize_vec.html), which collects all tokens into a `Vec`, and the [`pg_params`](https://docs.rs/voyager-lex/latest/voyager_lex/pg_params/index.html) helpers |

For a `no_std` build that never allocates:

```bash
cargo add voyager-lex --no-default-features
```

[`Lexer`], [`split_statements`] and every token type work without `alloc`. They are plain iterators, so `count()`, `find()` and `filter()` work on them directly.

## Usage

### Tokenize a query

```rust
use voyager_lex::{DialectConfig, Lexer, TokenKind};

let query = "MATCH (p:Person {name: $name}) RETURN p.age // adults only";

// `non_trivia()` skips whitespace, newlines and comments.
let tokens: Vec<(TokenKind, &str)> = Lexer::new(query, DialectConfig::CYPHER_NEO4J)
    .non_trivia()
    .map(|token| (token.kind, token.text(query)))
    .collect();

assert_eq!(tokens[0], (TokenKind::Ident, "MATCH"));
assert!(tokens.contains(&(TokenKind::NamedParam, "$name")));
assert_eq!(tokens.last(), Some(&(TokenKind::Ident, "age")));
```

A [`Token`] is `Copy` and holds only a [`TokenKind`] and a [`Span`] (two `u32` byte offsets). It takes 16 bytes, however long the text it covers.

### The dialect changes the meaning

```rust
use voyager_lex::{DialectConfig, Lexer, TokenKind};

let first_kind = |src: &str, dialect| Lexer::new(src, dialect).next().unwrap().kind;

// Double quotes: an identifier in SQL, a string in Cypher.
assert_eq!(first_kind("\"name\"", DialectConfig::SQL_POSTGRES), TokenKind::QuotedIdent);
assert_eq!(first_kind("\"name\"", DialectConfig::CYPHER_NEO4J), TokenKind::StringLit);

// `$1`: a positional parameter in SQL, a named parameter in Cypher.
assert_eq!(first_kind("$1", DialectConfig::SQL_POSTGRES), TokenKind::PositionalParam);
assert_eq!(first_kind("$1", DialectConfig::CYPHER_NEO4J), TokenKind::NamedParam);
```

### Split a script into statements

[`split_statements`] splits only on a top-level `;`. A `;` inside a string, a dollar-quoted function body or a comment stays part of its statement.

```rust
use voyager_lex::{DialectConfig, split_statements};

let script = "
    CREATE FUNCTION one() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;
    -- a comment; with a semicolon
    SELECT one();
";

let statements: Vec<&str> = split_statements(script, DialectConfig::SQL_POSTGRES)
    .filter(|statement| statement.has_code)
    .map(|statement| statement.text(script).trim())
    .collect();

assert_eq!(statements.len(), 2);
assert!(statements[0].ends_with("LANGUAGE sql"));
assert!(statements[1].ends_with("SELECT one()"));
```

### Report malformed input precisely

```rust
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, TokenKind, byte_offset_to_line_col};

let src = "SELECT 1;\nSELECT 'unterminated FROM t";

let error = Lexer::new(src, DialectConfig::SQL_POSTGRES)
    .find(|token| token.is_error())
    .expect("the open quote is reported");

assert_eq!(error.kind, TokenKind::Error(LexErrorKind::UnterminatedString));
// Line and column are 1-based; the error starts at the opening quote.
assert_eq!(byte_offset_to_line_col(src, error.span.start as usize), (2, 8));
```

### Adjust a dialect

Presets are plain `Copy` values with public fields. Start from the closest preset and change what differs:

```rust
use voyager_lex::{DialectConfig, Lexer, TokenKind};

let mut dialect = DialectConfig::SQL_DUCKDB;
dialect.line_comment_slash_slash = true;

let kinds: Vec<TokenKind> = Lexer::new("SELECT 1 // trailing note", dialect)
    .map(|token| token.kind)
    .collect();
assert_eq!(kinds.last(), Some(&TokenKind::LineComment));
```

### Without an allocator

Nothing below allocates, so it also works in a `no_std` build:

```rust
use voyager_lex::{DialectConfig, Lexer, split_statements};

let script = "CREATE (:A); CREATE (:B); MATCH (n) RETURN count(n);";

let statements = split_statements(script, DialectConfig::CYPHER_NEO4J)
    .filter(|statement| statement.has_code)
    .count();
let has_errors = Lexer::new(script, DialectConfig::CYPHER_NEO4J).any(|token| token.is_error());

assert_eq!(statements, 3);
assert!(!has_errors);
```

## Dialect Presets

| Preset | For |
| :--- | :--- |
| `SQL_POSTGRES`, `SQL_POSTGRES_SCS_OFF`, `sql_postgres(scs)` | PostgreSQL, with `standard_conforming_strings` on, off, or chosen at run time |
| `SQL_POSTGRES_PGQ` | PostgreSQL SQL/PGQ (experimental: no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) |
| `sql_postgres_age(scs)` | The outer SQL of an Apache AGE query, including its `%s` placeholder |
| `CYPHER_AGE_BODY` | The Cypher text inside an Apache AGE `cypher('graph', $$ ... $$)` call |
| `SQL_DUCKDB`, `SQL_DUCKPGQ` | DuckDB and the DuckPGQ extension |
| `CYPHER_NEO4J`, `CYPHER_NEO4J_5`, `CYPHER_25` | Neo4j 5 and Cypher 25 |
| `CYPHER_MEMGRAPH` | Memgraph |
| `CYPHER_FALKORDB` | FalkorDB |
| `ISO_GQL` | ISO GQL (from the specification only; no engine to test against) |

All presets are associated constants or `const fn`s on [`DialectConfig`].

## Conformance Coverage

The JSON conformance table (`tests/conformance_cases.json`) is checked offline for every preset. Live lanes replay it against these servers:
- PostgreSQL 19;
- PostgreSQL 18 with Apache AGE, including `cypher()` bodies;
- Neo4j 5 and Neo4j 2026.04;
- FalkorDB;
- Memgraph.

Three lanes differ:
- **Memgraph** is opt-in (`VOYAGER_LEX_MEMGRAPH=1`), because that engine has crashed under adversarial probes. It asserts only the cases marked verified and leaves the rest explicitly `unverified`.
- **DuckDB** is checked against the embedded `duckdb` Python package on an in-memory database, not a server. `tests/duckdb_whitespace_sweep.py` compares the engine's whitespace set with the lexer's over every `Cf`, `Zs`, `Zl`, `Zp` and `Cc` code point.
- **ISO GQL** has no live engine; it follows the specification only.

Property tests (`tests/proptest_invariants.rs`) check these invariants on generated input:
- arbitrary UTF-8 never panics;
- the tokens cover the whole source with no gaps or overlaps, and joined together give back the input;
- trivia edits do not change the non-trivia tokens;
- a `;` inside a literal or comment never splits a statement.

## Statement Splitting Contract

[`split_statements`] yields one segment per top-level `;`, including empty and trivia-only segments (`has_code == false`):

- a leading `;` produces an empty first segment, and `;;` produces two;
- a trailing `;` does not produce an extra final segment;
- segment spans include leading trivia and exclude the terminating `;`.

To ask "is this exactly one statement?", filter on `has_code` (and usually `!has_error`) instead of checking `count() > 1`.

## Fail-Closed Error Tokens

Unterminated strings, quoted identifiers, dollar-quoted strings and block comments produce `TokenKind::Error(LexErrorKind::...)`, spanning to the end of the input. The lexer never panics on them and never treats the input as valid.

[`TokenKind::Symbol`] marks a byte that the dialect gives no meaning to. A server may reject or reinterpret such a byte, so a guard must not treat it as ordinary code.

Voyager's PostgreSQL and Apache AGE driver guards use these rules:
- they refuse any `Error` token, reporting the construct and byte offset as `UNTERMINATED_QUERY_TEXT`;
- otherwise they classify the statement by its leading keyword;
- they do not reject a statement just because it contains a `Symbol` token.

## Performance

`benches/lexer_bench.rs` is a Criterion benchmark (`cargo bench -p voyager-lex`). These results are Criterion's median estimates, measured on one development laptop:

- **CPU:** Intel Core i5-11300H (4 cores / 8 threads, 3.1 GHz base, 4.4 GHz boost)
- **RAM:** 16 GB
- **OS:** Fedora Linux (kernel 7.3), plugged in, `balanced` power profile, otherwise idle
- **Toolchain:** rustc 1.100.0, `release` profile

| Fixture | All tokens | Non-trivia only |
| :--- | :--- | :--- |
| 90-byte SQL query | 733 ns (109 MiB/s) | 643 ns (125 MiB/s) |
| 500-byte Apache AGE query | 1.51 µs (247 MiB/s) | 1.39 µs (268 MiB/s) |
| 1 KB Cypher 25 query | 6.95 µs (135 MiB/s) | 6.26 µs (150 MiB/s) |
| 10 KB migration script | 58.8 µs (182 MiB/s) | 51.0 µs (210 MiB/s) |

Splitting the 10 KB migration script into statements takes 42.3 µs (254 MiB/s). Your numbers will differ by machine; run the benchmark to compare.

The design target is 500 MB/s and under 200 ns per short query. It is not met yet; that work is a tracked follow-up.

In Voyager, the first hot-path caller is `voyager_drivers::postgres::prepare_postgres_statement`:
- **Cost:** on an 81-byte statement, preparation is about 0.25 µs slower per call than with the earlier hand-written scanner (1.46 µs against 1.21 µs, median of five runs).
- **In context:** that is about 0.25% of a local database round trip (100 µs or more).
- **One pass:** the COPY and read-only guards share a single pass over the text instead of scanning once each.

## Versioning

`voyager-lex` is released together with the other Voyager crates and has the same version number. Before 1.0, a new minor version (for example 0.6 to 0.7) may contain breaking changes.

[`TokenKind`], [`LexErrorKind`], [`DialectConfig`] and the mode enums are `#[non_exhaustive]`, so new token kinds, error kinds and dialect settings can arrive without a breaking release. Include a wildcard arm when you `match` on them.

## License

Licensed under either of [Apache License, Version 2.0](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE) or [MIT license](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT), at your option.
