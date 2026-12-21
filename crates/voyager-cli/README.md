# voyager-cli

[![crates.io](https://img.shields.io/crates/v/voyager-cli.svg)](https://crates.io/crates/voyager-cli)
[![crates.io downloads](https://img.shields.io/crates/d/voyager-cli.svg)](https://crates.io/crates/voyager-cli)
[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)
[![MSRV](https://img.shields.io/badge/MSRV-1.87-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/Cargo.toml)

`voyager` is the command-line interface for Voyager OGM. One binary runs queries and an interactive shell against Neo4j, Memgraph, FalkorDB, Apache AGE and PostgreSQL SQL/PGQ, compiles Query Spec documents to each engine's dialect, inspects live schemas and manages migrations.

![Shell table with the datatype row and numeric alignment](https://raw.githubusercontent.com/tanishq-kumar/voyager/main/crates/voyager-cli/docs/gifs/shell-datatypes.gif)

## Install

- Prebuilt archives for Linux, macOS and Windows: [GitHub Releases](https://github.com/tanishq-kumar/voyager/releases), with `SHA256SUMS`, GitHub build provenance attestations and the `voy` alias; verification commands are in the [install reference](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#install).
- cargo-binstall: `cargo binstall voyager-cli`
- Cargo: `cargo install voyager-cli`
- Python: `pip install "voyager-ogm[cli]"` or `pip install voyager-cli` (with `uv`, use `uv add` or `uv pip install`)

Check the installed version with `voyager --version`. Release archives include the `voy` alias; `cargo install`, `cargo binstall` and `pip` install only `voyager`, so add `alias voy=voyager` (bash/zsh) or `Set-Alias voy voyager` (PowerShell) if you want the short name. The Linux `-gnu` archives need glibc 2.28 or newer and the static `musl` archive runs on any x86_64 Linux.

## Quick start

```bash
# open the interactive shell with the local profile
voyager shell -p local

# run a raw query and print a table
voyager exec -p local 'MATCH (p:Person) RETURN p.name LIMIT 5'

# compile a Query Spec v1 document to two dialects
voyager compile query.spec.json --dialect cypher,sql_pgq

# check build facts and a Memgraph connection
voyager doctor --uri bolt://localhost:7688

# write a starter voyager.toml
voyager init --name myapp
```

The commands above assume a profile such as this one in `voyager.toml` (or `[tool.voyager.profiles.local]` in `pyproject.toml`):

```toml
[profiles.local]
uri = "bolt://localhost:7687"
username = "neo4j"
password_env = "NEO4J_PASSWORD"
dialect = "cypher"
read_only = false
```

`voyager init` writes a complete starter configuration with `[project]`, `[migrations]`, `[defaults]`, `[ui]`, `[codegen]` and `[profiles.local]`. Keep secrets in `NEO4J_PASSWORD` (or another approved variable) rather than a plaintext `password` in a committed file.

## Commands

| Command | Purpose |
| :--- | :--- |
| `voyager shell` | Start the interactive multi-engine REPL with completion, history and schema commands |
| `voyager exec` | Run a raw query, Query Spec or compiled JSON and stream rows as table, JSON, JSONL or CSV |
| `voyager explain` | Print a query plan with `EXPLAIN`, `PROFILE`, `EXPLAIN ANALYZE` or `GRAPH.PROFILE` |
| `voyager introspect` | Print a live database's labels, relationships, properties, constraints and indexes |
| `voyager compile` | Compile a Query Spec v1 document to one or more dialects |
| `voyager validate` | Validate a Query Spec v1 document without emitting a statement |
| `voyager fmt` | Canonically format a Query Spec v1 document, or check formatting |
| `voyager migrate` | Plan, apply, validate, lint and roll back schema migrations and report drift |
| `voyager init` | Write a starter `voyager.toml` or `[tool.voyager]` in `pyproject.toml` |
| `voyager config show` | Print the resolved configuration with secrets redacted |
| `voyager trust` | Approve a project's `schema_command` and committed `password_env` names |
| `voyager doctor` | Report build facts, or check a resolved database connection with a ping |
| `voyager errors` | List registered diagnostic codes or inspect one code offline |
| `voyager completions` | Generate bash, zsh, fish or PowerShell completion scripts |

`--format` is a per-subcommand option: most commands accept `text` and `json`, while `exec`, `explain` and `shell` accept `table`, `json`, `jsonl` and `csv`. Every command documents its exit codes in `--help`.

## Shell highlights

The interactive shell runs on Neo4j, Memgraph, FalkorDB, Apache AGE and PostgreSQL SQL/PGQ with the same profiles, credentials and guardrails as `exec`.

- Multiline editing: statements submit on `;` outside strings and comments, the editor keeps earlier lines editable, and history hints and `:history`/`:rerun` work per profile and project.
- Context-aware completion: labels after `(n:`, relationship types after `-[r:`, properties after `n.` (scoped to the variable's positive labels), `:params` names after `$`, keywords elsewhere, and complete meta-command argument menus with an explicit Tab/Enter rule.
- Interactive tables: compact nodes, relationships, paths, bytes, points, lists and maps; a dimmed datatype row with right-aligned numeric columns; `:datatypes [on|off]`; `:expanded [auto|on|off]` vertical records; and width fitting on narrow terminals.
- Session tools: `:schema`, `:labels`, `:rels`, `:indexes`, `:describe <label|:REL_TYPE>`, `:refresh`, `:auto-refresh`, `:format`, `:params`, `:limit`, `:timing`, `:export`, `:compile`, `:explain`, `:begin`/`:commit`/`:rollback`, `:profile` and `:help`.
- Guardrails and history: raw statements use the same read-only and protected checks as `exec` (including inside transactions), and history is stored per profile and project under the platform data directory, never inside the project.

```text
voyager[local:neo4j]> MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age LIMIT 3;
voyager[local:neo4j]> :describe Person
voyager[local:neo4j]> :datatypes off
voyager[local:neo4j]> :expanded auto
voyager[local:neo4j]> :params {"name": "Ada"}
voyager[local:neo4j]> :history 5
voyager[local:neo4j]> :rerun 4
voyager[local:neo4j]> :quit
```

![Shell :describe with the Tab completion menu](https://raw.githubusercontent.com/tanishq-kumar/voyager/main/crates/voyager-cli/docs/gifs/shell-describe.gif)

![Shell expanded record view on a narrow terminal](https://raw.githubusercontent.com/tanishq-kumar/voyager/main/crates/voyager-cli/docs/gifs/shell-expanded.gif)

![Shell history rerun](https://raw.githubusercontent.com/tanishq-kumar/voyager/main/crates/voyager-cli/docs/gifs/shell-history-rerun.gif)

See the [GIF gallery](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/GALLERY.md) for every recording with captions and exact commands.

## Connecting basics

Connection flags are shared by `doctor`, `introspect`, `exec`, `explain`, `shell`, `config show` and the connected `migrate` subcommands: `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env` and the global `--env-file`.

| Engine | URI forms |
| :--- | :--- |
| Neo4j | `bolt://`, `neo4j://` (TLS: `+s`, `+ssc`) |
| Memgraph | `bolt://`, `memgraph://` (TLS: `+s`, `+ssc`) |
| FalkorDB | `redis://`, `falkordb://` (TLS: `rediss://`, `falkordbs://`); graph via `--graph-name` or `?graph=` |
| Apache AGE | `age://` or `postgresql://...?dialect=age` |
| PostgreSQL SQL/PGQ | `postgresql://` (needs `?graph=<name>` for `introspect`) |
| DuckDB (embedded) | `duckdb://` (reported by `doctor` without opening the database) |

Values resolve in the order CLI flags, environment variables (`VOYAGER_URI`, `VOYAGER_PROFILE`, `VOYAGER_DIALECT`, `VOYAGER_OPTIMIZE`, `NO_COLOR`, then `--env-file`), project configuration and the active profile's defaults.
Passwords come from URI userinfo or `--password-env VAR`; they are never accepted on the command line. PostgreSQL and Apache AGE require a username; Bolt and Redis connect without authentication only when the server allows it.
TLS uses the `+s`/`+ssc` URI schemes or PostgreSQL `sslmode`, with private CA, client certificate and server-name parameters documented in the reference. A read-only or protected profile is a guardrail, not a sandbox: use a least-privilege database role for isolation.

### Project configuration and `voyager trust`

Settings are read from `.voyager.local.toml`, `voyager.toml` (or `[tool.voyager]` in `pyproject.toml`) and the user config, in that order. A committed profile may only name a standard password variable such as `NEO4J_PASSWORD` until `voyager trust` approves it. `voyager config show` prints the merged result with secrets redacted. Details: [connecting, profiles and trust](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#connecting).

## Exit codes

| Code | Meaning |
| :--- | :--- |
| `0` | Success |
| `1` | Invalid spec or schema, or a failed check |
| `2` | Usage or configuration error |
| `3` | Database, timeout or guardrail failure |
| `4` | File or path error |
| `5` | Unsupported dialect, engine or feature |
| `130` | Cancelled by Ctrl-C |

## Links

- Full reference: [REFERENCE.md](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md)
  - [Install](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#install)
  - [Connecting](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#connecting)
  - [Commands](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#commands)
  - [`voyager shell`](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#voyager-shell)
  - [Output, colour and interactivity](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#output-colour-and-interactivity)
  - [Exit codes](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#exit-codes)
  - [MSRV](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#msrv) and [License](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/REFERENCE.md#license)
- [GIF gallery](https://github.com/tanishq-kumar/voyager/blob/main/crates/voyager-cli/docs/GALLERY.md)
- Per-command options and exit codes: run `voyager <command> --help`
  - Examples: `voyager compile --help`, `voyager exec --help`, `voyager shell --help`, `voyager migrate status --help`
- Main repository: [github.com/tanishq-kumar/voyager](https://github.com/tanishq-kumar/voyager)
- Changelog: [CHANGELOG.md](https://github.com/tanishq-kumar/voyager/blob/main/CHANGELOG.md)
