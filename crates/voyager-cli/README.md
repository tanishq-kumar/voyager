# voyager-cli

[![crates.io](https://img.shields.io/crates/v/voyager-cli.svg)](https://crates.io/crates/voyager-cli)
[![crates.io downloads](https://img.shields.io/crates/d/voyager-cli.svg)](https://crates.io/crates/voyager-cli)
[![CI](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml/badge.svg)](https://github.com/tanishq-kumar/voyager/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE)
[![MSRV](https://img.shields.io/badge/MSRV-1.87-blue.svg)](https://github.com/tanishq-kumar/voyager/blob/main/Cargo.toml)

The command-line interface for Voyager OGM. It is a single binary, `voyager`
(the release archives also include the short alias `voy`), providing:

- `doctor` reports build facts, or checks a database connection with `--uri`.
- `introspect` prints a live database's graph schema.
- `compile` compiles a Query Spec v1 JSON document to one or more dialects (`--dialect cypher,sql_pgq`).
- `exec` runs a raw query, a Query Spec document, or `compile -f json` output against a profile and streams rows as a table, JSON, JSONL, or CSV.
- `explain` prints an engine query plan (`EXPLAIN`, `PROFILE`, or `EXPLAIN ANALYZE`).
- `shell` starts an interactive multi-engine REPL with multiline editing, history, highlighting and schema autocomplete.
- `validate` checks a Query Spec v1 document without emitting a statement.
- `fmt` canonically formats a Query Spec v1 JSON document (or checks formatting with `--check`).
- `errors` looks up registered diagnostic codes offline (or lists all registered codes).
- `completions` generates shell completion scripts (`bash`, `zsh`, `fish`, `powershell`).
- `init` writes a starter `voyager.toml` (or `[tool.voyager]` in `pyproject.toml`).
- `config show` prints the resolved configuration with secrets redacted.
- `trust` approves a project's `[project] schema_command` and committed `password_env` names.
- `migrate` plans, applies, validates, lints and rolls back versioned schema migrations and reports live drift.

`compile`, `validate`, and `fmt` take Query Spec v1 JSON. They do not parse
openCypher, ISO GQL or SQL/PGQ text; use the Rust or Python query builders for
that. `exec` and `explain` also accept a raw statement, which is sent to the
database unchanged.

## Install

### Prebuilt binaries (GitHub Releases)

Archives for Linux (`x86_64-unknown-linux-gnu`, static `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-gnu`), macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`), and Windows (`x86_64-pc-windows-msvc`) are attached to every [GitHub Release](https://github.com/tanishq-kumar/voyager/releases) as `voyager-cli-v<version>-<target>.tar.gz` (or `.zip` on Windows), alongside `SHA256SUMS` and GitHub build provenance attestations. macOS and Windows binaries are not OS code-signed yet. The Linux `-gnu` binaries need glibc 2.28 or newer (Debian 10+, Ubuntu 20.04+, RHEL 8+); the static `musl` binary runs on any x86_64 Linux, including Alpine.

Verify the checksum and attestation before unpacking:

```bash
# 1. Verify the SHA-256 checksum
grep "voyager-cli-v<version>-x86_64-unknown-linux-musl.tar.gz" SHA256SUMS | sha256sum -c -

# 2. Verify GitHub build provenance (requires GitHub CLI)
gh attestation verify voyager-cli-v<version>-x86_64-unknown-linux-musl.tar.gz --repo tanishq-kumar/voyager

# 3. Unpack and put the directory (with `voyager` and its `voy` alias) on your PATH
tar -xzf voyager-cli-v<version>-x86_64-unknown-linux-musl.tar.gz
```

### cargo-binstall

```bash
cargo binstall voyager-cli
```

### Cargo (from source)

```bash
cargo install voyager-cli
```

### Python (`pip` / `uv`)

Install the standalone CLI wheel or pull it in via the `cli` extra of `voyager-ogm`:

```bash
pip install "voyager-ogm[cli]"
# or standalone without the Python SDK:
pip install voyager-cli
```

Check the installed version:

```bash
voyager --version
```

### The `voy` alias

`voy` is a short alias for `voyager`. The release archives include it: a symlink
on Linux and macOS, and a `voy.cmd` shim on Windows. `cargo install`,
`cargo binstall` and `pip` install only `voyager`; add the alias yourself if you
want it:

```bash
alias voy=voyager                # bash / zsh
```

```powershell
Set-Alias voy voyager            # PowerShell
```

## Exit codes

Every subcommand documents the same exit codes in `--help`:

| Code | Meaning |
| :--- | :--- |
| `0` | Success |
| `1` | Invalid Query Spec document, schema, or compilation rejection; a failed `fmt` or migration check; an internal compiler error |
| `2` | Usage or configuration error, including unknown flags, a missing input or URI, empty piped stdin, an unknown or empty dialect list, an unknown `errors` code, a missing or unknown profile, malformed configuration, missing credentials, and a non-interactive confirmation prompt (`NON_INTERACTIVE_PROMPT`) |
| `3` | Connection, authentication, TLS, timeout, catalog query, execution, lock, or guardrail failure (`read_only`, `protected`, `MIGRATION_GUARDRAIL_BLOCKED`) |
| `4` | Input/output or path error, such as a missing `--env-file`, an unreadable spec or query file, or an unwritable output target |
| `5` | Unsupported valid dialect, engine, or feature (for example `introspect` on Apache AGE, DuckDB, or PostgreSQL without SQL/PGQ, or a build without the requested driver) |
| `130` | Cancelled by Ctrl-C |

`--format` is a per-subcommand option (not a global flag), so place it after
the subcommand: `voyager compile --format json`, not `voyager --format json
compile`. A `[ui] format = "json"` setting in `voyager.toml` applies to every
subcommand that supports JSON, including `doctor` and `validate`; pass
`--format text` to opt out for one invocation.

`validate` succeeds silently and exits `0`, so it can run in CI pipelines
without extra output. A validation failure prints one line to stderr in the
form `error: <command>: <json-pointer>: <message> (<ERROR_CODE>)`, and exits
`1`:

```text
error: validate: /bogus: Unknown root key 'bogus' in query spec dictionary (INVALID_SPEC)
```

A failure at the document root uses `<root>` in place of the JSON pointer.

In `--format json`, a failing command leaves stdout empty and writes exactly one
JSON error object to stderr. The `migrate validate`, `migrate lint --strict`,
`migrate status --check` and `migrate drift --check` failures keep their
structured report under `context.report` instead of printing it to stdout. A
mid-stream `exec` failure instead closes the open stdout document with
`"truncated": true`, `"aborted": true` and writes the single error object only to
stderr. Ctrl-C
during a connect or handshake cancels promptly, exits `130`, and writes the JSON
`CANCELLED` error object in JSON mode.

## Connection flags and resolution

`doctor`, `introspect`, `exec`, `explain`, `shell`, every `migrate` subcommand
that opens a connection, and `config show` accept the same flags with the same
meaning: `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`,
`--username`, `--password-env`, plus the global `--env-file`. `migrate status`,
`plan`, `apply`, `downgrade`, `lint` and `validate` accept `--migrations-dir`
for the migrations directory (`--dir` remains a visible alias, not a deprecated
spelling); `migrate drift`, `unlock` and `progress clear` use the configured
`[migrations] directory` instead.

On Redis/FalkorDB the graph name selects the graph database. It comes from
`--graph-name`, a profile `graph_name`, or a URI `?graph=`/`/graph` segment.
`--database` (or a profile `database`) is still accepted as the graph name when
none of those is set, but the CLI recommends `--graph-name` with a warning.
Read-only commands (`config show`, `doctor`, `introspect`, `migrate status`) do
not create a FalkorDB graph as a side effect of inspecting it.

Values for `--database`, `--graph-name` and `--dialect` are trimmed; a value
that is empty after trimming counts as unset.

JSON reporters use two separate keys: `protocol` is the wire protocol (`bolt`,
`postgres`, `redis`, `duckdb`) and `engine` is the server product detected from
the handshake (`neo4j`, `memgraph`, `falkordb`, `postgresql`, `age`, `duckdb`).
Commands that never handshake (`config show`, and `migrate plan|lint` without a
connection) report `engine` as `null` and keep `protocol` and the resolved
dialect. `doctor` adds `protocol_detail` with the negotiated version, and
`migrate` keeps the capability profile in `engine_target` alongside `engine` and
`protocol`; its nested `plan`, `drift`, and `diff` documents also use
`engine_target`.

FalkorDB 6.x serves only the Redis protocol on port 6379 and has no Bolt
listener. The FalkorDB-over-Bolt path is tested against the opt-in
`falkordb-bolt` service in `containers/compose.yaml` (FalkorDB 4.14.0, started
with `--profile falkordb-bolt`, host port 7689). A bare `bolt://` connection to
that service reports `engine: falkordb` with `protocol: bolt`: the driver
detects it from the Bolt handshake (FalkorDB reports the `Neo4j/5.13.x`
compatibility agent together with a UUID connection id), so `doctor`, `exec`,
`explain`, `introspect` and `shell` select FalkorDB rather than Neo4j. An
explicit FalkorDB agent is also recognised, while any other agent keeps its
reported product even when its connection id is a UUID. An explicit
`--dialect falkordb` or `--dialect memgraph` wins over the detected shell preset,
while the protocol-inferred dialect for a bare `bolt://` URI stays `cypher`; pass
`--dialect falkordb` when compiling for a FalkorDB Bolt server. `doctor` reports
the raw compatibility agent (for example `Neo4j/5.13.0`) as `server_version`
for this path because the server exposes no FalkorDB version over Bolt.

FalkorDB over Bolt ignores Bolt `mode: "r"` and has no plan-only `EXPLAIN`:
`explain` on a FalkorDB-over-Bolt connection (detected, or an explicit
`--dialect falkordb` on a `bolt://` URI) is refused with `UNSUPPORTED_FEATURE`
unless `--analyze` is given, and a read-only connection rejects mutating
statements client-side with `READ_ONLY_VIOLATION` before sending them. A Bolt
connection whose server product is not positively recognised as Neo4j or
Memgraph (including unrecognised or missing products) applies the same
client-side rejection. The classifier is lexical, so identifiers spelled like
mutation keywords (for example `n.create`, `n.set`, `:Set`, `:Delete`, including
backticked spellings) are also refused; use a `redis://` URI for server-side
`GRAPH.RO_QUERY` if you need those identifiers. FalkorDB over Bolt also
ignores `ROLLBACK`, so `shell` `:begin` (and any other explicit transaction)
is refused with `UNSUPPORTED_FEATURE` (exit `5`) and the message
`FalkorDB does not support transactions over Bolt: Bolt ROLLBACK is not honoured; use auto-commit statements or a redis:// URI`; auto-commit statements and `voyager migrate` (which already uses the graph-engine single-write path) keep working.

The resolver applies one precedence order:

1. CLI flag (`--uri`, `--database`, `--graph-name`, `--dialect`, `--username`,
   `--password-env`, `--profile`)
2. environment variable (`VOYAGER_URI`, `VOYAGER_PROFILE`, `VOYAGER_DIALECT`)
   from the process first and the `--env-file` second
3. project configuration (`.voyager.local.toml`, then `voyager.toml` or
   `pyproject.toml [tool.voyager]`, then the user config)
4. the active profile's defaults

`--env-file` uses the same `KEY=value` syntax as a `.env` file. An unquoted
inline ` # comment` is stripped from the value, while a `#` inside a quoted
value (or with no whitespace before it) is kept:

```dotenv
VOYAGER_DIALECT=cypher # local override
VOYAGER_PASSWORD="p#ss # word"
```

`[project] default_profile` and `VOYAGER_PROFILE` select a profile without
`--profile`. An explicit `--profile` or `VOYAGER_PROFILE` makes that profile's
URI win over `VOYAGER_URI`; without an explicit profile, `VOYAGER_URI` wins over
the `default_profile` URI. Profile credentials are used only when that profile's
URI is the target, so `--uri` and `VOYAGER_URI` never receive another profile's
password.

When a connection URI is present and neither `--dialect`, `VOYAGER_DIALECT`, a
profile, nor an explicit `[defaults] dialect` sets one, the dialect
is inferred from the URI scheme: `bolt://`/`neo4j://`/`memgraph://` -> `cypher`,
`redis://`/`falkordb://` -> `falkordb`, `age://` or a PostgreSQL URI with
`?dialect=age` -> `age`, `postgresql://` -> `sql_pgq`, and `duckdb://` ->
`duck_pgq`. An explicit `[defaults] dialect = "cypher"` therefore keeps
openCypher even on a PostgreSQL URI.

## `voyager compile`

```bash
voyager compile query.spec.json --dialect iso_gql
cat query.spec.json | voyager compile - --dialect sql_pgq --format json
```

The input is a Query Spec v1 JSON document (the same document accepted by
`compile_query_from_spec`), from a file or `-` for stdin. When the positional
input is omitted, `compile`, `validate` and `fmt` read piped stdin; a terminal
stdin with no positional input exits `2` instead of blocking, and empty piped
stdin also exits `2`.

Dialects are `cypher` (default), `cypher_25`, `falkordb`, `age`, `iso_gql`, `sql_pgq` and `duck_pgq`.

`--engine <ENGINE>` selects an engine profile for engine-specific compile
guards (`postgres19`, `duckpgq`, `age`, `neo4j_community`, `neo4j_enterprise`,
`memgraph`, `falkordb`). With `--engine memgraph` and `--dialect cypher`, a zoned
time literal, an offset-less `localtime` outside `HH:MM:SS`/exactly 3 fractional
digits/exactly 6 fractional digits, and a duration outside Memgraph's accepted
grammar (optional day plus ordered hour/minute/second components, no
year/month/week component, no fractional day with a time part, fraction only on
the last time component) are refused with `UNSUPPORTED_FEATURE` naming Memgraph
and the literal kind. With `--engine falkordb`, a `UNION`/`UNION ALL` anywhere
inside a `CALL { ... }` subquery (including nested bodies and the Cypher 25
`CALL () { ... }` form) is refused with `UNSUPPORTED_FEATURE` naming FalkorDB,
the minimum fixed version `4.22.6` and how to override (pass a known fixed
version only if you have verified your server) when the server version is an
affected C-engine release before 4.22.6 or is missing, unparseable, 5.x, 7.x or
later, or otherwise unknown; `4.22.6 <= v < 5.0.0` on the 4.x line and 6.x
releases (`6.0.0 <= v < 7.0.0`, the Rust engine) are allowed when the version is
known, while 5.x and 7.x or later fail closed. Offline `compile` has no server
version, so that shape fails closed unless `--engine-version` names a fixed
release (for example `--engine falkordb --engine-version 6.0.4`).
`--engine-version <VERSION>` requires `--engine`, must be `MAJOR.MINOR.PATCH`
ASCII digits with an optional leading `v` (an invalid format is `INVALID_INPUT`,
exit `2`, with a clear error), and supplies the server version for version-gated
guards; it is accepted with any `--engine` and ignored by guards that do not
depend on a server version. Leaving `--engine` unset keeps dialect output
byte-identical. An unknown engine name is `INVALID_INPUT` (exit `2`). `exec` and
`explain` accept the same flags for `--spec` input and, over a Bolt or Redis
connection, detect Memgraph or FalkorDB from the server product and pass the
reported FalkorDB graph module version when `--engine` is omitted. With
`--engine falkordb` and no `--engine-version`, they still connect and pass the
version detected from the connection instead of refusing before connecting.

### `--format text` (default)

Prints only the statement to stdout, so the output can be piped to a database
client. Warnings go to stderr. Parameters are omitted by default; pass
`--show-params` to print them as one JSON object on stderr:

```bash
voyager compile query.spec.json --dialect cypher
voyager compile query.spec.json --dialect cypher --show-params
```

### `--format json`

Prints one JSON object to stdout:

```json
{
  "statement": "MATCH (p:Person) RETURN p.name AS user_name",
  "parameters": {},
  "columns": [{ "name": "user_name", "alias": "user_name" }]
}
```

`warnings` is an array of warning objects using the same shape as every other
command (`{ "code"?, "severity": "warning", "message": ... }`); it is present on
success and on a failure payload. JSON mode never prints warning text to
stderr, so stderr carries at most one JSON object (the failure) when a command
fails.

`--graph-name <NAME>` sets the graph name used by the SQL/PGQ and Apache AGE
emitters. `--optimization-level <none|standard|aggressive>` selects the AST
optimiser level; `standard` is the default. `--optimize` is an explicit
`--optimization-level standard` and `--no-optimize` an explicit
`--optimization-level none`, so either flag wins over `[defaults]
optimization_level`. Passing more than one of `--optimize`, `--no-optimize`
and `--optimization-level` is a usage error (exit `2`), as is any level name
outside `none`, `standard` and `aggressive`.

### Multiple dialects

`--dialect` accepts a comma-separated list. Text output prints one
`-- [<dialect>]` section per dialect. JSON output is a single object keyed by
canonical dialect name, for example:

```json
{
  "cypher":  { "statement": "...", "parameters": {}, "columns": [] },
  "sql_pgq": { "statement": "...", "parameters": {}, "columns": [] },
  "warnings": []
}
```

A single dialect keeps the flat `statement`/`parameters`/`columns` shape. A
dialect listed twice (`--dialect cypher,cypher`) is de-duplicated in its
original order and reported once in the `warnings` array.

## `voyager exec`

`exec` has exactly three mutually exclusive input modes; an ambiguous or empty
invocation exits `2` instead of guessing:

```bash
# 1. Raw query or file, with optional parameters
voyager exec -p local 'MATCH (p:Person) RETURN p.name'
voyager exec -p local --file query.cypher --params '{"name":"Ada"}'
voyager exec -p local --file query.cypher --params-file params.json
cat query.cypher | voyager exec - -p local

# 2. Query Spec (compiled with the profile/default dialect)
voyager exec -p local --spec query.spec.json

# 3. The JSON emitted by `voyager compile -f json`
voyager compile query.spec.json -f json | voyager exec --compiled - -p local
```

A positional `-` reads the raw query from stdin, exactly like `--file -`, and
`explain` accepts it too. Only one input may consume stdin, so `exec -
--params-file -` is a usage error.

`--engine <ENGINE>` selects the compile engine profile for `--spec` input; when
it is omitted on a Bolt or Redis connection, a detected Memgraph or FalkorDB
server product applies the matching compile guards before the statement opens,
with the detected server version passed to the FalkorDB guard. With
`--engine falkordb` and no `--engine-version`, `exec` still connects and uses the
server version detected from the connection. `--engine-version <VERSION>`
supplies an explicit server version for version-gated guards, must be
`MAJOR.MINOR.PATCH` digits with an optional leading `v` (invalid formats exit
`2`), and requires `--engine`. On FalkorDB over Redis, the detected version is
the FalkorDB graph module version (for example `6.0.4` from module `ver`
`60004`) for every accepted FalkorDB URI form (`falkordb://`, `falkordbs://`,
and the namespace-prefixed forms), not the Redis or Valkey server version, which
stays in `ServerInfo.version` while the module version is
`ServerInfo.module_version`; if the module version is unavailable the guard
fails closed. The engine guards inspect only `--spec` input compiled by Voyager:
raw `--query`/`--file` text and `--compiled` input are sent as written and are
not AST-inspected. `--params` and
`--params-file` work with every input mode. With `--spec` and
`--compiled`, caller values are merged over the compiler's literal parameters
(a spec's `["param", "name"]` is bound by `--params '{"name": value}'`). Any
caller key in the reserved `$__v<n>` namespace (ASCII case-insensitive, so
`__v0` and `__V0` alike) is refused with `INVALID_INPUT` (exit `2`) even when the
compiled document does not use that name; rename the key. They are mutually
exclusive with each other, and a file that reads stdin cannot share it with the
query input.

Connection resolution matches `introspect`: an explicit `--profile` / `-p`, then
`VOYAGER_URI`, then project defaults in `voyager.toml`. `VOYAGER_PROFILE` and
`[project] default_profile` work without `--profile` or `--uri`. A profile with
`read_only = true` opens a wire-level read-only connection on Neo4j, Memgraph,
PostgreSQL and Apache AGE, and uses `GRAPH.RO_QUERY` on Redis/FalkorDB, so writes
are rejected by the server. Over the FalkorDB 4.x Bolt listener, which ignores
Bolt `mode: "r"`, and on a Bolt connection whose server product is not positively
recognised as Neo4j or Memgraph (including unrecognised or missing products), a
read-only connection rejects mutating statements client-side with
`READ_ONLY_VIOLATION` before sending them; because the classifier is lexical,
identifiers spelled like mutation keywords (for example `n.create`, `n.set`,
`:Set`, `:Delete`, including backticked spellings) are also refused. Pass
`--read-only` to tighten a writable profile; it never loosens one. `read_only` is a guardrail, not a sandbox: use a least-privilege database role for
isolation. On PostgreSQL, `COPY ... TO STDOUT` and `COPY ... FROM STDIN` streaming are
unsupported and refused client-side on every connection with `UNSUPPORTED_FEATURE`
(use `SELECT` to query rows); read-only connections also route queries through the
extended protocol (`Parse`/`Bind`/`Execute`) and refuse `COPY ... FROM`,
`COPY ... TO PROGRAM`, file-target `COPY`, and `DO` blocks because `DO` bodies can
call functions with side effects. On every PostgreSQL and Apache AGE connection, a
statement that ends inside a string literal, quoted identifier, block comment, or
dollar-quoted string is refused client-side as `UNTERMINATED_QUERY_TEXT` (exit `2`),
and the error names the construct and its byte offset; nothing is sent to the server. A `protected` profile lexes raw `exec` and `shell` statements using the target engine's syntax rules (PostgreSQL / Apache AGE SQL rules vs Cypher rules), refuses destructive clauses (including `DELETE`, `DETACH DELETE`, `REMOVE`, `DROP`, `TRUNCATE`, property erasure `SET x.p = null`, and replace-all `SET n = ...`, while keeping `SET n += ...` and non-null property assignments allowed) and unknown statement kinds, allows non-destructive `CALL { ... }` subqueries, `CYPHER <version>` prefixes, `PROFILE`, `LET`, `FILTER`, and `FOR`, requires every procedure `CALL` anywhere to name a known read-only procedure (including full-text and vector search procedures), inspects the body of an AGE `cypher()` call, and blocks destructive or metadata-less compiled input and destructive raw `explain --analyze`; pass `--allow-destructive` to lift that block for one invocation.
Protected is a guardrail, not a sandbox: other function calls inside a read (for
example an AGE `drop_graph` call) are not inspected.

Output formats:

- `--format table` (default) renders an aligned table after buffering up to the
  row cap.
- `--format json` streams rows as they arrive and emits one object with `engine`,
  `protocol`, `columns`, `rows` (objects keyed by column), `row_count`,
  `truncated`, the shared top-level `warnings` array, and `column_types` as the
  last key of the document (one datatype label per column, parallel to
  `columns`, inferred incrementally from every emitted row). `column_types` uses
  the same labels as the shell datatype
  row: `int`, `float`, `decimal`, `bool`, `str`, `date`, `time`, `local_time`,
  `datetime`, `local_datetime`, `duration`, `point`, `bytes`, `list<T>` (or
  `list` for an empty or mixed list), `map`, `node`, `relationship`, `path`,
  `uuid`, `json`, `struct` or another declared metadata name, `a|b` for exactly
  two non-null types, `mixed` for more, and `unknown` when no type is available.
  Types come from declared protocol column metadata when present (PostgreSQL and
  Apache AGE, including zero-row results), otherwise from every non-null value
  in the rows of the document; zero-row results without metadata report
  `unknown` per column (Apache AGE reports `agtype`). JSONL, CSV, the shell JSON
  format and `:export` do not include `column_types`.
- `--format jsonl` writes one JSON object per row.
- `--format csv` writes a header row followed by comma-separated values.

Non-finite floats never become `null`: table and CSV print `NaN`, `Infinity`
and `-Infinity`; JSON and JSONL use the Query Spec tag
`{"$voyager_float": "NaN"}` (or `"Infinity"` / `"-Infinity"`) at every nesting
depth, except a non-finite float inside a PostgreSQL SQL/PGQ map, where
`jsonb_build_object` turns the value into a JSON string such as `"NaN"`.
Emitters inline non-finite literals into the statement text, so `compile -f
json` does not produce a tagged parameter for one; `exec --compiled` reads the
tag in a compiled document's parameter map (for example a user-supplied or
older compiled document) and restores the value. Dates and datetimes use ISO
8601 expanded years for years outside `0000..=9999` (`-0001-01-01`,
`0000-01-01`, `+10000-01-01`) when the driver decodes the date type (Neo4j,
Memgraph, FalkorDB and Apache AGE); PostgreSQL SQL/PGQ returns BC and 5-digit
dates as server text unchanged (for example `0001-01-01 BC` or `10000-01-01`).
CSV text cells that begin with `=`, `+`, `-`, `@`, a tab or a carriage return
get a leading single quote so a spreadsheet does not evaluate that text cell as
a formula; numeric and temporal cells keep their sign by design and are not
neutralised (for example `-5` and `-0001-01-01`).

Rows stream as they arrive from Neo4j, Memgraph, PostgreSQL and Apache AGE;
JSON, JSONL and CSV do not buffer the full result there. JSON infers
`column_types` incrementally as rows stream and appends it as the last key of
the document, covering every emitted row up to the row cap. The FalkorDB
driver parses a whole RESP reply before rows are written, so FalkorDB output is
buffered in the driver and `--limit` bounds the output (and the rows encoded
into it) rather than server memory. Stdout stops at `[defaults] limit` (100)
rows by default: JSON
sets `"truncated": true`, while table, JSONL and CSV print one coded
`ROW_LIMIT_REACHED` warning to stderr. Use `--limit 0` or `--all` to read every
row. `--limit <N>` sets an explicit cap. The cap is separate from the wire fetch
size: a large `--limit` reads further chunks at a clamped, engine-safe fetch size
instead of asking the server for the whole cap at once, so any valid `--limit`
works on every engine. On a colour TTY, table output is fitted to the terminal
width: long headers and cells truncate with `…`, trailing columns are dropped
with a `… N more columns` note when even one-cell columns do not fit, and a dim
hint points at `--format json` or `--output <file>`. Piped output,
`--non-interactive`, `NO_COLOR`/`--color never` output and JSON/JSONL/CSV keep
full values byte for byte. `--output <file>` / `-o` writes the same
format to a file atomically (sibling temporary file then rename), preserves the
existing file's permissions, refuses a read-only target, writes a plain ASCII
table, and is unlimited unless `--limit` is explicit. On an error or Ctrl-C the
temporary file is discarded and the previous target is left untouched; stdout
JSON is closed with `"truncated": true`, `"aborted": true` and the single JSON
error object is written to stderr so the document stays valid without
duplicating the error.

`--timeout <duration>` accepts `500ms`, `5s`, `2m`, or plain seconds and is
passed to the driver's execution timeout. Ctrl-C cancels the running query
through the driver cancel handle, closes an in-progress JSON document, and
exits `130`.

Database errors carry `statement`, `hint`, and `position` (`offset`, `line`,
`column`) in JSON output. Text output prints the failing statement with a caret
under the reported position. `--params` values are never printed, and
credentials in statements are redacted.

## `voyager explain`

`explain` accepts the same input modes and connection flags as `exec`,
including a positional `-` that reads the raw statement from stdin:

```bash
voyager explain -p local 'MATCH (p:Person) RETURN p.name'
cat query.cypher | voyager explain - -p local
voyager explain -p local --spec query.spec.json
voyager explain -p local --analyze 'MATCH (p:Person) RETURN p.name'
```

Neo4j and Memgraph use `EXPLAIN`, and `--analyze` uses `PROFILE`. PostgreSQL
(including SQL/PGQ) and Apache AGE use `EXPLAIN (FORMAT JSON)`, and `--analyze` uses
`EXPLAIN (ANALYZE, FORMAT JSON)`. Because `ANALYZE` executes the statement it is
refused on a read-only profile unless the statement is read-only, and a
protected profile refuses destructive statements. A raw statement (positional or
`--file`) with `--analyze` fails closed: a protected profile blocks it unless
`--allow-destructive` is given, and a read-only FalkorDB profile over Redis
refuses it because `GRAPH.PROFILE` has no read-only server-side mode (use
`--compiled` with verified non-mutating metadata instead). Bolt `mode: "r"` and
the PostgreSQL read-only transaction still reject writes hidden inside
`--analyze` on Neo4j, Memgraph, PostgreSQL and Apache AGE; FalkorDB over Bolt
ignores Bolt `mode: "r"`, and any Bolt server whose product is not positively
recognised as Neo4j or Memgraph (including unrecognised or missing products)
cannot be trusted to enforce it, so their read-only connections reject
mutations client-side. FalkorDB over Redis uses `GRAPH.EXPLAIN`, and `--analyze` uses
`GRAPH.PROFILE`. FalkorDB over Bolt has no plan-only `EXPLAIN`: `explain`
without `--analyze` is refused with `UNSUPPORTED_FEATURE` and exits `5` (use the
Redis URI for `GRAPH.EXPLAIN`); with `--analyze` it runs under the analyze
governance above. `explain` honours `--timeout` and Ctrl-C on every engine. `--engine <ENGINE>`
selects the compile engine profile for `--spec` input; when omitted on a Bolt or
Redis connection, a detected Memgraph or FalkorDB server product applies the
matching compile guards to the compiled spec with the detected server version.
With `--engine falkordb` and no `--engine-version`, `explain` still connects and
passes the version detected from the connection (the FalkorDB graph module
version on Redis); `--engine-version <VERSION>` supplies an explicit version in
`MAJOR.MINOR.PATCH` digits with an optional leading `v` (invalid formats exit
`2`) and requires `--engine`. The guards inspect only `--spec` input compiled by
Voyager; raw `--query`/`--file` text and `--compiled` input are sent as written
and are not AST-inspected.

Text output prints the plan; `--format json` and `--format jsonl` return it
under `plan` with `engine`, `protocol`, `mode`, `statement`, and the shared
`warnings` array. `plan` is always a JSON array: a structured engine plan is one
plan object (Neo4j, PostgreSQL, Apache AGE, SQL/PGQ), Memgraph keeps its plan
lines as strings, FalkorDB contributes its one text element, and an engine that
returned no plan gives `[]`.

## `voyager shell`

`shell` is an interactive REPL over the same connection flags, profiles,
read-only guardrail and credential rules as `exec`:

```bash
voyager shell -p local
voyager shell --uri bolt://neo4j@example:7687 --password-env NEO4J_PASSWORD
```

Statements are submitted when a line ends with `;` outside strings and comments;
otherwise the editor keeps the whole statement in one multiline buffer, shows a
`...` continuation prompt aligned under the primary prompt, and lets you edit
earlier lines with the arrow keys. On terminals that support bracketed paste
(`TERM` set and not `dumb`), pasted text, including multiple lines, is inserted
as text and runs only when you submit it; otherwise a pasted newline is treated
as Enter. Submit one top-level statement at a time: a buffer
containing several statements is rejected with `EXECUTION_ERROR` instead of being
split or merged. Raw statements run the same protected and read-only governance
as `exec` before execution, including inside transactions, and
`:explain --analyze` keeps the fail-closed check described for `voyager explain`.
Typing `:` at the start of a line opens the meta-command menu with a one-line
description for each command; it filters as you type and stays open on Backspace
or Delete while the line is still a meta-command or argument prefix (it closes
when `:` is deleted, Esc is pressed, or nothing matches). The menu follows the current
buffer: every matching command is shown, including a single match (prefix or
complete command) with its description, and nothing is shown when there are no
matches. A sole match is offered in the menu or inline and is never
auto-inserted while you type; only Tab accepts it. After a deletion the dimmed
inline hint stays suppressed until the line grows again, while the menu list
itself remains. Right and End accept the dimmed inline hint (history hints stay
visibly dimmed when no menu is shown; reedline draws the menu row instead of the
inline hint while a meta-command suggestion is shown), and the menu follows the
new buffer. Esc closes the menu until the next edit. On a meta line the menu
highlight always shows what Enter does. An argument menu for a command that is
valid without an argument (for example `:help `, `:timing `, `:format ` or
`:auto-refresh `) draws no selected item until Tab or an arrow key moves the
highlight, so Enter with the argument still empty submits the command and shows
its current state. A command that requires an argument (for example `:describe `,
`:export` or `:compile`) highlights its first suggestion, and Enter accepts it
(press Enter again to run the accepted command). An argument that exactly matches
an available value (such as `:describe Person` or `:format json`) submits as typed
instead of being replaced by a longer prefix match, and bare `:describe` submits
and prints its usage error. A partial argument such as `:format j` still accepts
the highlighted match. On a query line, Enter accepts the
highlighted entry when the explicit Tab completion menu is open, and otherwise
closes an automatic suggestion menu and submits or continues the statement; a
query-context menu (labels, relationships, properties, parameters or keywords)
closes as soon as you type a character that cannot continue the current token
(space, `)`, `}`, `,`, `;` and similar punctuation). Meta-command matching is
case-sensitive like command parsing.
Meta-command arguments complete too (`:format ` lists `table`, `json`, `jsonl`, `csv`;
`:timing `, `:auto-refresh ` and `:datatypes ` list `on`, `off`; `:expanded ` lists `auto`, `on`,
`off`; `:describe ` lists labels and
`:`-prefixed relationship types; `:help ` lists meta-command names). Exact matches are
offered too (for example `:format json` lists `json` and `jsonl`), and nothing is
suggested once the argument is followed by a space or another token. Accepting a meta-command that
takes arguments by Tab or by Enter from the meta-command menu, including Tab on an
exact command name such as `:describe`, leaves the trailing space and opens those
argument suggestions right away (for example `:ti<Tab>` shows `on`/`off` and
`:fo<Tab>` shows the four formats); commands without arguments such as `:labels`
show no argument menu. From an empty-argument menu for a command valid without an
argument (`:help`, `:timing`, `:format`, `:auto-refresh` and the like), no item is
drawn selected until you move the selection with Tab or an arrow key, and Enter
submits the command and shows its state; a required-argument menu (`:describe`,
`:export`, `:compile`) highlights its first suggestion and Enter accepts it, with a
second Enter running the accepted command.
`:timing`, `:auto-refresh` and `:datatypes` accept `on`/`off` (and `true`/`false`/`1`/`0`) in
any case; `:expanded` accepts `auto`, `on` or `off` (and `true`/`false`/`1`/`0`) in any case. A line starting with `:` that has no meta-command hint falls back to
history hints, still with deletion suppression.
Query completion is context-aware: `(n:` offers node labels only, `-[r:` relationship
types only, `n.` property keys, `$` the names set with `:params` that are valid bare
identifiers, and keywords elsewhere; positional SQL/AGE placeholders are left alone.
When the variable before the dot has positive labels in the same statement (for
example `MATCH (n:Person) RETURN n.`, label expressions such as `(n:Person|Company)`
and `n:(Person|Company)`, repeated bindings, or `WHERE n:Person OR n:Company`),
`n.` completion offers the union of those labels' sampled properties; negated
labels such as `WHERE NOT n:Company` or `n:!Company` are ignored, and an unlabeled
or unknown variable, a `WITH ... AS n` rename, or an unrecognized label expression
keeps the full property list.
Typing `:` or `$` in a statement opens the matching query-context menu without
auto-inserting a sole match, and the menu closes on punctuation that cannot continue
the current token. Pressing Tab while that automatic menu is showing switches to
the explicit Tab completion menu, so Tab, moving the selection and Enter inserts the
chosen entry without submitting the statement.
Suggestions never appear inside strings or comments, and Tab opens or cycles the
completion menu anywhere and accepts a sole match; for example `:he<Tab>` on an empty
prompt completes to `:help` (meta-command completion applies only when no statement
is pending). The prompt shows the detected engine (`neo4j`, `memgraph`,
`falkordb`, `postgres` or `age`, and `bolt` when a Bolt server reports an
unrecognised product), `[*]` while a transaction is open, and `[ro]` for a
read-only session. On startup a dim two-line banner on stderr reports the version,
engine, server version (for FalkorDB the graph module version and the server
version, for example `falkordb 6.0.4 (server 8.10.2)`), singular-aware schema
counts and how to get help; `-q` suppresses that banner. When PostgreSQL SQL/PGQ
introspection cannot run because the URI has no `?graph=<name>`, the banner reports
`schema: n/a` with a one-line hint to pass `?graph=<name>` or `--graph-name`. After each statement
in table format a compact footer reports the row count, mutation counters for writes
and, with `:timing on`, the elapsed time (`time: <client> ms (server: <server> ms)` when a
server reports one: Neo4j and other Bolt servers (`t_last` from PULL, else `t_first`
from PULL or the RUN SUCCESS `t_first`), Memgraph (PULL `plan_execution_time`, converted to
whole milliseconds by rounding down), FalkorDB
over Redis (`Query internal execution time`); a reported value below 1 ms prints
`(server: <1 ms)`, while a server
that reports nothing, including PostgreSQL and Apache AGE whose summaries carry only
client-measured elapsed time, prints `time: <client> ms`); `-q` suppresses the footer too.
Up/Down move between the lines of an unfinished statement and recall history
only from its first or last line, and Ctrl-L redraws the whole statement.
Left closes an open completion menu and moves the cursor in the buffer; Right
accepts an inline hint when present, moves the cursor, and keeps the meta menu
consistent with the resulting buffer.
Copy and paste use the terminal's own copy/paste shortcuts. History hints are
dimmed. Ctrl-C cancels a running query and returns to the prompt, and Ctrl-C at
the prompt clears the whole current input and any open completion menu before
printing `input cleared`. Ctrl-D exits on an empty prompt and
deletes the character under the cursor when text remains; because an unfinished
statement stays in the editor, press Ctrl-C to discard it, then Ctrl-D. Bracketed
paste and click-to-cursor markers are emitted only when `TERM` is set and not
`dumb`. `shell`
requires an interactive stdin and stdout: when either is piped it fails
immediately with a usage error (exit `2`) that points at `voyager exec` for
scripted work. With `-f json`, startup failures render as the canonical JSON
error object on stderr and startup warnings (history or schema introspection)
are recorded in the JSON `warnings` array; other result formats keep the text
error line. Database
text is escaped before table and plain-text output, so
control characters in a value, column name or server error cannot drive the
terminal.

| Meta-command | Purpose |
| :--- | :--- |
| `:schema` | Print the cached live schema |
| `:labels` | List node labels |
| `:rels` | List relationship types |
| `:indexes` | List catalog indexes |
| `:describe <label\|:REL_TYPE>` | Describe one label or relationship type from the cached schema |
| `:profile` | Show the active profile, URI (credentials redacted), dialect and settings |
| `:format [table\|json\|jsonl\|csv]` | Show or set the result format |
| `:params [<json>\|clear]` | Show, set or clear query parameters |
| `:begin` | Open an explicit transaction (coded error where the engine cannot) |
| `:commit` | Commit the open transaction |
| `:rollback` | Roll back the open transaction |
| `:compile <file\|json>` | Compile a Query Spec document to the current dialect using the connected engine guards (detected Memgraph/FalkorDB product and FalkorDB graph module version, like `exec --spec`) |
| `:explain [--analyze] [query]` | Explain a query or the last statement, with the same fail-closed `--analyze` governance as `explain` |
| `:timing [on\|off]` | Show or toggle per-query timing |
| `:datatypes [on\|off]` | Show or toggle the datatype row in interactive table output |
| `:expanded [auto\|on\|off]` | Show or toggle the expanded vertical record view |
| `:limit [<n>\|0]` | Show or set the row cap (`0` disables it) |
| `:auto-refresh [on\|off]` | Show or toggle automatic schema refresh |
| `:export <file>` | Write the last result (subject to `:limit`) to a file atomically |
| `:refresh` | Refresh schema autocomplete (bounded sample) |
| `:help [command]` | List the commands grouped by section, or show one command's usage, description and arguments |
| `:history [text\|N]` | List each distinct numbered history entry once at its latest position, matching entries or the last N distinct entries, without changing the history |
| `:rerun <N>` | Load the history entry at absolute position N into the prompt for editing without executing it (multiline newlines restored; positions hidden by `:history` dedupe also load) |
| `:quit` | Leave the shell (an open transaction is rolled back after a warning) |

`:help` renders grouped sections (Schema, Query, Transactions, Output, Session)
plus a compact Editing key list, wrapped to the current terminal width (80 columns
when unknown); narrow terminals put each usage on its own line above its wrapped
description. `:help <command>` accepts the name with or without the leading `:`
and an unknown name is an error.

`:describe <label>` and `:describe :<relationship-type>` print the facts present in the cached
schema: properties with their types, the constraints and indexes that apply, relationship
endpoints when the cached schema knows them, and entry counts; the command reads only the cached
schema without querying the graph. The cached schema reads catalog facts and samples at most 100
entities per label or relationship type: one sampling query per label and two per relationship
type, each with `LIMIT 100`, run sequentially on connect and on `:refresh`, so a property type or
endpoint the sample never observed shows `?` or empty; on a Memgraph server without catalog
label/edge-type metadata commands it also scans labels and relationship types. An unknown name is an
error naming `:labels` or `:rels`; on engines without schema introspection the command says
`:describe` is unavailable.

`:expanded [auto|on|off]` shows each row as a vertical record block headed by
`─[ RECORD N ]─`, with one `column │ value` line per column reusing all compact
interactive cell formatting (nodes, relationships, paths, bytes, points, lists and
maps), and the datatype in parentheses when `:datatypes` is on. It is off by default;
`auto` switches to records only when the table does not fit the terminal width, and
every line is clipped to the terminal width; when a column label and type do not fit
on one line, the value is shown indented on the next line. A result with no rows
keeps the normal header table in every mode. The record view applies only to
interactive colour table output: `:export`, piped/non-TTY output, `NO_COLOR` sessions
and JSON/JSONL/CSV output keep the shared renderer (`voyager exec` uses the shared
renderer with TTY width fitting as described above).

`:history [text|N]` lists each distinct statement once at its latest absolute history
position, in chronological order: with no argument it lists every distinct entry, with
`text` it lists entries containing that text (case-insensitive), and with a non-negative
integer `N` it lists the last N distinct entries. It never changes the history, and the
`:history` line itself is not recorded.

`:rerun <N>` loads the history entry at absolute position N into the prompt for editing
without executing it; entries hidden by `:history` dedupe also load, and multiline
entries return with their newlines restored. Invalid or
out-of-range numbers are usage errors, and `:rerun` itself is not recorded.

`:limit` and `:format` share the row-cap and encoding rules of `exec`, including
the `ROW_LIMIT_REACHED` warning when a result is truncated; buffered results are
capped to the same limit, so `:limit 0` is the explicit way to keep every row.
Quitting with an open transaction warns first and then rolls it back. If a
commit fails, the shell attempts a rollback and says whether the transaction was
discarded, so a later `:rollback` does not silently target a transaction that is
already gone. Meta-commands that take no argument reject trailing text with a
usage error, and `:explain` only treats a whole `--analyze` token as the flag.
Warnings are scoped to the result that produced them. `:compile` applies the same
connected-engine guards as `exec --spec`: on a Bolt or Redis connection it
passes the detected Memgraph or FalkorDB engine and the detected FalkorDB graph
module version to the Query Spec compiler, so a guarded shape on an affected or
unknown FalkorDB connection is refused before anything is sent. Schema
autocomplete reads catalog labels, relationship types, constraints and indexes, then
samples at most 100 entities per label or relationship type for property keys and
endpoints: one sampling query per label and two per relationship type, each with
`LIMIT 100`, run sequentially on connect and on `:refresh`; on a Memgraph server
without catalog label/edge-type metadata commands it falls back to scanning labels and
relationship types during schema refresh.
Automatic schema refresh is off by default. Enable it per session with
`:auto-refresh on`, with `--auto-refresh`, or with `[shell] auto_refresh = true` in
project configuration (`--no-auto-refresh` and `:auto-refresh off` override a
configured value). It refreshes after a successful statement with `CREATE`, `MERGE`,
`DROP` or `ALTER` in clause position outside strings and comments (including inside
dollar-quoted Apache AGE `cypher()` bodies on PostgreSQL-protocol connections), or
after result counters report labels, indexes, constraints, nodes or relationships
created. Identifiers after `.`, aliases after `AS`, map keys before `:`, and quoted
identifiers do not trigger a refresh; statements starting with `EXPLAIN` are
skipped, while `PROFILE` still triggers because it executes. Inside an explicit
transaction the refresh is deferred until `:commit` and dropped on `:rollback`; a
short dim summary is printed when the schema counts change, and a failed refresh
warns on stderr in every format. While automatic refresh is off, the first
schema-changing statement prints a one-time hint pointing at `:refresh` and
`:auto-refresh`; `-q` suppresses that hint, the schema summary and the auto-refresh
warning while errors still print. When introspection is unsupported (detected from
the error code, not the engine name), the schema is marked unavailable for the
session: the banner reports `schema: n/a`, auto-refresh turns off with one
explanatory warning (and `:auto-refresh on` warns once and stays off), and the
off-state hint is not shown.

Interactive table cells are compact and fit the terminal: the first column is no
longer bold, long cells end with `…` and a hint points at `:format json` or `:export`
for the full values, `NULL` is dimmed and distinct from the string `"NULL"`, and nodes
and relationships render as `(:Person {name: "Ada", …})` and `[:KNOWS {since: 2020}]`.
Compact node cells prefer identifying properties (`name`, `title`, `id`, `key`, `email`)
over property order when choosing the one property shown. Paths render as a directed chain
such as `(:Person {name: "Ada", …})-[:KNOWS]->(:Person {…})`, folding the middle hops of
paths longer than two hops into `…(+N hops)…` (or `hop` for one). Bytes render as
`<0 bytes>` when empty and otherwise `<N bytes: deadbeef…>` with at most the first four
bytes in hex, points as
`point(x: 1.5, y: 2.0, srid: 4326)` (adding `z` for 3D), and lists and maps use spaced
elements, unquoted plain-identifier map keys, and at most five entries followed by
`… (+N)`.
An empty result renders just the header and bottom border instead of a blank data
row, followed by the usual `0 rows` footer.
Interactive table results also show a dimmed datatype row under the column headers
when the terminal supports the interactive renderer. It is on by default;
`:datatypes off` removes it (and restores the previous layout), and
`[shell] datatypes = false` sets the startup default. Types come from the protocol
column hints when PostgreSQL reports a declared type, so zero-row and all-`NULL`
columns still show it; otherwise they are inferred from the non-null cell values.
A column with two types shows `a|b`, three or more show `mixed`, and a column with
no type information shows `unknown`; homogeneous lists show `list<T>`. Labels use
`int`, `float`, `decimal`, `bool`, `str`, `date`, `time`, `local_time`, `datetime`,
`local_datetime`, `duration`, `point`, `bytes`, `list`, `map`, `node`,
`relationship`, `path` and the engine's own name for other values, shortened on
narrow terminals (for example `local_datetime` to `local_dt`). `int`, `float` and
`decimal` columns are right-aligned, with `NULL` following the column's alignment,
and numbers are printed raw without thousands separators. The datatype row counts
in the column width calculation and column dropping.
These rendering changes apply only to interactive table output on a colour terminal;
`:export`, piped output and `NO_COLOR` output keep the shared renderer, piped/non-TTY
`voyager exec` keeps the shared renderer (colour-TTY `exec` fits the width as described
above), and the JSON/JSONL/CSV formats keep full values and their previous `time:`
stderr timing line. Narrow terminals down to 5 columns are honoured (columns are
dropped from the right with a `… N more columns` note), and tabs in cells expand to
spaces before width calculations. The startup banner and table footer are session
chrome rather than table rendering: the banner is written to stderr (never stdout,
so JSON stdout stays parseable), and the table footer appears in table format even
under `NO_COLOR`; both are suppressed by `-q`. Shell errors (including startup,
env-file and connect failures) omit the redundant `shell:` prefix, keep
`context.command` as `shell` in JSON failures, and do not print a second caret block
when the server message already has one.

Cypher and SQL keywords are highlighted according to the profile dialect; no SGR
colour sequences are emitted when color is disabled (`NO_COLOR`, `CI` or
`--color never`).

History is stored per profile and project root under the platform data directory
(`$XDG_DATA_HOME/voyager` or `~/.local/share/voyager` on Linux and macOS,
`%APPDATA%\voyager` on Windows), never inside the project. The history file is
created with mode `0600`. Multiline statements are stored as one entry. Statements
that look like they contain credentials are not recorded: a URI with userinfo, an
assignment to a credential-looking key, or a `:params` document whose keys look
secret. `:quit` and `:exit` are not recorded, and `:history` and `:rerun` are not recorded so
running them leaves the history unchanged.

The REPL is built with the default-on `shell` Cargo feature (reedline). Build
with `--no-default-features` for a minimal binary; the `shell` subcommand stays
present but exits with a coded error saying shell support was not compiled in.

## `voyager init`

```bash
voyager init
voyager init --dir services/api --dialect falkordb
voyager init --pyproject --force
voyager init --name billing
```

`init` writes a starter `voyager.toml` with `[project]`, `[migrations]`,
`[defaults]`, `[ui]`, `[codegen]` and a `[profiles.local]` example that reads its
password from `VOYAGER_PASSWORD`; `--pyproject` writes `[tool.voyager]` into an
existing or new `pyproject.toml` instead. The project name defaults to the
target directory's name, so `--dir .` uses the current directory; pass `--name`
to override it. `--dialect` accepts the same names as `compile` and an unknown
name is a usage error (exit `2`) before anything is written.

An existing configuration is overwritten only with `--force`, or after the
overwrite prompt is answered yes. `--force` means "overwrite without asking" and
is the flag to use in scripts; the global `--yes` answers the prompt yes. Both
writes go through the shared atomic writer, so a failed or interrupted write
leaves the previous file intact and a read-only target fails with `INVALID_PATH`
(exit `4`).

## `voyager config`

```bash
voyager config show
voyager config show --profile prod --format json
voyager config show --dir services/api
```

`config show` prints the merged project, local, user, environment and profile
configuration with secrets redacted, including the effective connection and
dialect and the resolved `[shell]` settings (`auto_refresh` and `datatypes`). It
never connects, so `engine` is `null` and `protocol` and the resolved dialect are
still reported.

## `voyager migrate`

```bash
voyager migrate status --uri bolt://localhost:7687
voyager migrate plan --dialect cypher --dir migrations
voyager migrate apply --profile local --dry-run
voyager migrate downgrade --profile local --to base --yes
voyager migrate validate --dir migrations --write-sum
voyager migrate lint --dir migrations --strict
voyager migrate unlock --profile local --force --yes
voyager migrate progress clear --profile local --yes
```

`status`, `plan`, `apply`, `downgrade`, `lint` and `validate` accept
`--migrations-dir` (visible alias `--dir`); `drift`, `unlock` and `progress
clear` use the configured `[migrations] directory`. `downgrade`, `unlock
--force` and `progress clear` ask for confirmation before changing the database.
Answering no exits `0` with `Cancelled; no changes were made.`; `--yes` answers
the prompt, and a non-interactive run without it fails with
`NON_INTERACTIVE_PROMPT` (exit `2`). Pass `--yes` in scripts that downgrade or
force-recover a lock. `migrate downgrade --dry-run` takes no lock and executes
no DDL, so it never prompts.

`--write-sum` writes `voyager.sum` atomically. A failed write leaves any
previous checksum manifest untouched.

## Project configuration and `voyager trust`

Upward project config discovery checks `voyager.toml` (or `pyproject.toml`
`[tool.voyager]`) and `.voyager.local.toml`, stopping at `HOME`, `.git`, and
filesystem boundaries and emitting a coded hint when a config file lies above
those boundaries or is skipped on Unix because its owner is neither the current
user nor root (on non-Unix platforms such as Windows, file-ownership checks are
not enforced). Symlinked `voyager.toml`, `.voyager.local.toml`, and
`pyproject.toml` files that define `[tool.voyager]` are rejected with
`CONFIG_ERROR` (a symlinked `pyproject.toml` without `[tool.voyager]` is ignored;
the user config layer `~/.config/voyager/config.toml` is unaffected).

A `.voyager.local.toml` that is tracked by git, or whose tracking status cannot
be determined (for example when `git` is unavailable, failing closed), is treated
as a committed layer, so plaintext `password` values and non-allowlisted
`password_env` names are refused there unless `--password-env` or `voyager trust`
is used. Committed profiles only honour exact credential variable names
(`VOYAGER_PASSWORD`, `VOYAGER_<NAME>_PASSWORD`, `NEO4J_PASSWORD`,
`MEMGRAPH_PASSWORD`, `FALKORDB_PASSWORD`, `PGPASSWORD`, `POSTGRES_PASSWORD`,
`AGE_PASSWORD`, excluding `*_URI`/`*_URL`/`*_DSN`) unless `voyager trust`
records them (bound per profile to its committed URI scheme and `host:port`, so
changing a committed URI invalidates approval) or `--password-env` is passed,
and committed `[migrations]` paths must resolve inside the project root.

`voyager config show` accepts `--password-env` as the same per-invocation escape
hatch as `exec` and the migration command: it lets a committed profile's
`password_env` name load for that one command without a `voyager trust` record,
and it never prints the secret. Prefer `voyager trust` to approve the variable
persistently.

`voyager trust` asks for confirmation before it writes the trust record. `--yes`
answers that prompt; without it, a non-interactive run exits `2` with
`NON_INTERACTIVE_PROMPT` and writes nothing. `--list` and `--revoke` never
prompt. Answering no prints `Cancelled; no changes were made.` and exits `0`.

`voyager trust` records the `[project] schema_command` text, `voyager.toml` (or
the `[tool.voyager]` table of `pyproject.toml`), `.voyager.local.toml` when and
only when it defines `[project] schema_command` (independently of git tracking
status or git availability, keeping digests identical across developer and
gitless environments), and the in-project input files the command names or runs
(shell-parsed arguments excluding output flags `-o` / `--output` / `--out` and
shell redirection targets `>` / `>>` / `&>`, globs, `Makefile` / `justfile` for
`make` / `gmake` / `just`, resolved `-m` modules for `python` / `uv run`, and
scripts passed to `sh` / `bash`). Positional output filenames without `-o` or
`>` remain bound as arguments, and changing other files that the command reads
indirectly requires running `voyager trust` again. Files larger than 1 MiB and
out-of-project or symlinked-outside targets cannot be trusted.

## `voyager validate`

```bash
voyager validate query.spec.json
cat query.spec.json | voyager validate -
```

Validation builds the query without emitting a statement. It exits `0` when the
document is valid and prints nothing. When it is invalid it prints the JSON
Pointer and message for the first structural error (with its Voyager error code)
to stderr and exits `1`.

## `voyager doctor`

### Build facts

Without a connection target (no `--uri`, `VOYAGER_URI`, or profile URI), or
with `--build-only`, `doctor` prints only facts it can check in the current
build:

```text
$ voyager doctor
voyager: <version>
voyager-ogm: <version>
driver protocol features: bolt, postgres, redis
TLS: enabled (rustls; bolt+s, rediss, PostgreSQL sslmode)
supported dialects: cypher, cypher_25, falkordb, age, iso_gql, sql_pgq, duck_pgq
query spec: v1 revision 1
connection check: skipped (no target configured; pass --uri or -p <PROFILE>, or use --build-only)
```

With `--build-only` the connection-check row says it was skipped by that flag
instead, and an unused `--uri` or profile is reported as ignored. In a project
whose configuration fails to load, plain `doctor` with no explicit target prints
the configuration error as a warning and still exits `0` with build facts; an
explicit `--uri` or `--profile` keeps the configuration error fatal.

`driver protocol features` lists the driver protocols compiled into this
binary. Builds can opt out with Cargo features (`--no-default-features` and then
`bolt`, `postgres`, `redis` and/or `tls`). A URI for a protocol that is not compiled in
fails the check with a message naming the missing feature; so does a TLS URI in a
build without `tls`.

### Connection check

```bash
voyager doctor --uri bolt://localhost:7687 --username neo4j --password-env NEO4J_PASSWORD
voyager doctor -p local
voyager doctor --uri age://postgres:secret@localhost:5455/voyager_graph --graph-name social
voyager doctor --uri bolt://localhost:7688
voyager doctor --uri redis://localhost:6379
voyager doctor --uri duckdb:///path/to/local.duckdb
voyager doctor --uri 'bolt+s://neo4j@db.example.com:7687' --password-env NEO4J_PASSWORD
voyager doctor --uri 'rediss://cache.internal:6380?tls_ca_file=/etc/voyager/ca.pem'
voyager doctor --uri 'postgresql://app@pg.internal/graph?sslmode=verify-full&sslrootcert=/etc/voyager/ca.pem' --password-env PGPASSWORD
voyager doctor --build-only
```

TLS URIs (`bolt+s://`, `bolt+ssc://`, `rediss://`, PostgreSQL `sslmode`) work as in
`voyager-drivers`; a private CA, a client certificate or a server name override are
URI parameters (`tls_ca_file` / `sslrootcert`, `tls_cert_file` / `sslcert`,
`tls_key_file` / `sslkey`, `tls_server_name`). The reported protocol ends in
`over TLS` when the connection is encrypted.

With a network connection target, `doctor` resolves the profile and flags exactly
like `exec`/`introspect`, connects through `voyager-drivers`, sends a `ping` (a
trivial round trip), and reports (embedded DuckDB is described below and sends
no ping):

- the active profile, and in JSON output where the URI came from (`uri_source`:
  `flag`, `profile`, `env`, or `env_file`);
- the endpoint, database and graph name; for embedded DuckDB (`duckdb://...`)
  `doctor` does not open the database or send a ping, and reports the endpoint as
  the database path (or `:memory:`) with `latency: not measured (embedded DuckDB)`
  / JSON `latency_ms: null` and `status: ok`; the coded warning
  `DUCKPGQ_DDL_NOT_TRANSACTIONAL` is emitted instead of a ping result;
- the engine product and the wire protocol, including the negotiated Bolt or
  RESP version (`protocol_detail` in JSON);
- the server version when the driver exposes it (Bolt server agent,
  PostgreSQL `server_version`, or Redis/FalkorDB version). On the FalkorDB 4.x
  Bolt listener this is the raw Neo4j compatibility agent, for example
  `Neo4j/5.13.0`, while `engine` is `falkordb`; on FalkorDB over Redis this
  stays the Redis/Valkey server version and `doctor` adds a `module version`
  text row and `module_version` JSON key when the FalkorDB graph module version
  is available (for example `6.0.4`);
- the resolved dialect (`cypher`, `falkordb`, `age`, `sql_pgq`, ...);
- the ping round-trip latency in milliseconds (network targets only; for
  embedded DuckDB `doctor` does not open the database or ping it, so text output
  says `latency: not measured (embedded DuckDB)` and JSON reports
  `latency_ms: null`).

### Credentials

Credentials are optional. A URI can carry them in its userinfo, `--username`
overrides the URI username, and `--password-env VAR` reads the password from an
environment variable. Passwords are never accepted on the command line and the
CLI does not prompt for one; an unset environment variable is a usage error
(exit `2`, `MISSING_CREDENTIALS`).

With no username and no password, `doctor` connects without authentication.
Each protocol does this differently:

| Protocol | No credentials |
| :--- | :--- |
| Bolt (`bolt://`, `neo4j://`, `memgraph://`) | Sends the Bolt `none` authentication scheme. Servers with authentication enabled reject this. |
| Redis/FalkorDB (`redis://`, `falkordb://`) | Sends `HELLO 3` without `AUTH`. Servers with a password reject this with `WRONGPASS`/`NOAUTH`. |
| PostgreSQL/AGE (`postgresql://`, `age://`) | Not possible: the startup message must name a role, so a username is required. |

So `voyager doctor --uri bolt://localhost:7688` checks a Memgraph instance that
has authentication disabled, and `voyager doctor --uri redis://localhost:6379`
checks a FalkorDB instance that has no password. PostgreSQL URIs must name a
user, either in the URI (`postgresql://postgres@localhost:5432/voyager_graph`)
or with `--username`. A password without a username is an error. For servers
that do require authentication, keep the credentials in the URI or pass
`--username` plus `--password-env`.

DuckDB is embedded and is not opened over a URI, so `doctor --uri duckdb://...`
reports the embedded engine without opening the database or sending a ping,
reports the endpoint as the database path (or `:memory:`) instead of a network
address, and emits the coded warning `DUCKPGQ_DDL_NOT_TRANSACTIONAL`: DuckPGQ
property-graph `CREATE`, `ALTER` and `DROP PROPERTY GRAPH` are not transactional
and `ROLLBACK` does not undo them.
Voyager is tested against DuckDB 2.0.1 with the DuckPGQ community extension
installed for that build (`INSTALL duckpgq FROM community;`); its
`duckdb_extensions().extension_version` is an opaque build hash, not a semantic
release. Voyager runs a single property-graph DDL statement with no bound
parameters unprepared and refuses DuckPGQ graph names containing a single
quote, double quote or backtick with `INVALID_INPUT` before any I/O;
multi-statement strings containing property-graph DDL are executed as before
(not guaranteed unprepared), so send property-graph DDL as its own statement.
In `execute_bulk`, each executed batch whose parameters mapping is empty runs a
single property-graph DDL statement unprepared; normal `BulkIngestionPlan`
batches carry the `batch` key and so follow the previous path.
DuckPGQ (the DuckDB extension) is the generally available SQL/PGQ target Voyager supports today; other databases such
as Oracle Database 23ai ship SQL/PGQ (`GRAPH_TABLE`) but are not Voyager
targets yet. PostgreSQL SQL/PGQ stays experimental and is tested against a
PostgreSQL 19 Beta 1-3 build: no released PostgreSQL version has SQL/PGQ (it was
reverted before PostgreSQL 19 GA and removed from master, and the PostgreSQL 20
development branch has no SQL/PGQ grammar). For PostgreSQL
URIs, `doctor` reports `age` for `age://` URIs or PostgreSQL URIs carrying an
AGE graph parameter; otherwise it probes `pg_catalog.pg_propgraph_element` to
check SQL/PGQ support, reporting `sql_pgq` without warnings when supported or
emitting the coded warning `POSTGRES_PGQ_UNSUPPORTED` (in both text stderr and
`--format json`) when the server lacks SQL/PGQ.

## `voyager introspect`

`introspect` reads a live database's labels, relationship types with their
endpoints, properties, constraints and indexes, and prints them:

```bash
voyager introspect --uri bolt://localhost:7687 --username neo4j --password-env NEO4J_PASSWORD
voyager introspect --uri bolt://localhost:7688 --format json
voyager introspect --uri "falkordb://localhost:6379?graph=social"
voyager introspect --uri "postgresql://postgres@localhost:5456/voyager_graph?graph=social" --password-env PGPASSWORD
```

Credentials work as for `doctor`, and `introspect` accepts the same connection
flags (`-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`,
`--username`, `--password-env`, `--env-file`). `--sample-size` falls back to
`[defaults] sample_size` (default `1000`) when omitted. `--format text` (the
default) prints a
summary; `--format json` prints the same JSON as the library call
(`voyager_drivers::introspect` in Rust, `voyager_ogm.introspect_schema` in
Python). `nodes` and `relationships` have the shape of the Python
`export_schema(models)` result, so a model export and a live database can be
compared key by key. `constraints`, `indexes` and `source` (engine, protocol,
version, edition, database, sample size) are added. Keys a database cannot know
are `null`: `model`, `description`, `attribute`, `has_default`, `constraints`
(the `Field` value constraints) and a node's `relationship_attributes`.

How properties are filled in:

- `unique`: a single-property uniqueness or key constraint.
- `nullable`: `false` only with an existence (`NOT NULL`) or key constraint.
- `primary_key`: `true` only for a key constraint (Neo4j Enterprise node key,
  PostgreSQL primary key), otherwise `null`.
- `indexed` / `index_type`: a single-property index that does not back a
  constraint.
- `type`: a type constraint or declared column type if there is one, else the
  value types of at most `--sample-size` (default 1000) entities per label or
  relationship type: one type gives that type, mixed values give `ANY`, no
  values give `null`. Relationship endpoints are sampled the same way, except
  on PostgreSQL where the property graph declares them.

| Engine | Catalogs read |
| :--- | :--- |
| Neo4j 5.13+ | `db.labels()`, `db.relationshipTypes()`, `SHOW CONSTRAINTS`, `SHOW INDEXES`, `valueType()` |
| Memgraph | `SHOW CONSTRAINT INFO`, `SHOW INDEX INFO`, `valueType()`; labels from `SHOW NODE_LABELS INFO` when schema metadata is enabled, else a label scan |
| FalkorDB | `db.labels()`, `db.relationshipTypes()`, `db.indexes()`, `db.constraints()`, `typeOf()` (over Redis for the URI's graph; over the opt-in 4.x Bolt listener the same catalogs read the server's default graph) |
| PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) | `pg_propgraph_*` catalogs plus the element tables' keys, `NOT NULL`, unique constraints and indexes; needs `?graph=<name>` |
| Apache AGE, DuckDB | not supported (exit `5`) |

Neo4j Community Edition has no existence or key constraints, so every property
there is reported nullable.

## `voyager fmt`

```bash
voyager fmt query.spec.json                 # format in place (atomic rename)
voyager fmt query.spec.json --check         # exit 1 with FMT_CHECK_FAILED on a diff
cat query.spec.json | voyager fmt           # format piped stdin to stdout
voyager fmt query.spec.json --stdout --format json
```

`fmt` validates the document first, then orders top-level keys canonically
while preserving pattern property map order (parameter numbering depends on
it). `--stdout` never writes the file; text mode prints the formatted document
and JSON mode returns `{formatted, changed, path?, content?}`, where `content`
is present whenever the formatted bytes were not written in place. In-place
writes use a sibling temporary file plus rename and keep the original
permissions.

## `voyager errors`

```bash
voyager errors                    # table of every registered code
voyager errors FMT_CHECK_FAILED   # detail for one code
voyager errors --format json      # every entry with code, severity, cause, fix, example
```

The registry is generated from `spec/diagnostics/registry.toml` into the
published `voyager-ogm` crate, so `errors` works offline and from an installed
binary. On a colour TTY, the listing and per-code tables fit the terminal width
(see `voyager exec`); the truncation hint points at `--format json`. Unknown
codes exit `2` with `INVALID_INPUT`.

## `voyager completions`

```bash
voyager completions bash
voyager completions zsh
voyager completions fish
voyager completions powershell
```

Completion scripts use the binary name `voyager`.

## Output, color, and interactivity

Global options apply to every subcommand:

- `--color auto|always|never` controls ANSI color. `auto` enables color only on
  a TTY and is turned off by `NO_COLOR`, `CI`, `--non-interactive`, or
  `[ui] color = false`. `always` is an explicit override of `NO_COLOR`, `CI`
  and `--non-interactive` for stderr text, but JSON payloads remain
  escape-free.
- `--non-interactive` disables prompts, spinners, and auto color.
- `--yes` / `-y` answers confirmation prompts without reading stdin; without it,
  a prompt in a non-interactive run exits `2` with `NON_INTERACTIVE_PROMPT`.
  JSON mode (`--format json`, or `[ui] format = "json"`) is always
  non-interactive, so a prompting command needs `--yes` there even on a TTY; a
  declined prompt is only possible in text mode and prints
  `Cancelled; no changes were made.` on stderr.
- `--quiet` suppresses warnings and informational diagnostics on stderr (JSON
  payloads still carry `warnings`).
- `--verbose` / `-v`, `-vv`, and `RUST_LOG` control stderr logging.

On a TTY, `doctor`, `errors`, `trust --list` and `exec` tables use bordered
Unicode tables. On a colour TTY, `errors` and `exec` tables are fitted to the
terminal width with `…` truncation and a hint; piped output,
`--non-interactive`, `NO_COLOR`/`--color never` output and JSON/JSONL/CSV keep
full values byte for byte. `introspect`, `explain`, `migrate` and `config show` print plain
text. Piped output keeps plain `key: value` and columnar lines. Spinners appear
only on an interactive stderr and never in JSON mode, and the spinner line is
cleared on errors, panics, and Ctrl-C (exit `130`).

## MSRV

Rust **1.87.0** (the workspace `rust-version`).

## License

MIT OR Apache-2.0. See [LICENSE-MIT](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT) and [LICENSE-APACHE](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE).

## Links

- Repository: <https://github.com/tanishq-kumar/voyager>
- Changelog: <https://github.com/tanishq-kumar/voyager/blob/main/CHANGELOG.md>
